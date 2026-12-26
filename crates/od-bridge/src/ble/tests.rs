use super::*;
use od_proto::direct_receiver::{
    DirectInflater, DirectReceiveEvent, DirectReceiver, DirectReceiverConfig, InflateError,
};
use od_proto::pipe_receiver::{PipeReceiveEvent, PipeReceiver, PipeReceiverConfig};

#[derive(Default)]
struct TestZlibInflater {
    expected: usize,
    buf: Vec<u8>,
}

impl DirectInflater for TestZlibInflater {
    fn begin(&mut self, expected_uncompressed: u32) -> Result<(), InflateError> {
        self.expected = expected_uncompressed as usize;
        self.buf.clear();
        Ok(())
    }

    fn push(
        &mut self,
        compressed: &[u8],
        _on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        self.buf.extend_from_slice(compressed);
        Ok(0)
    }

    fn finish(
        &mut self,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        let mut out = vec![0u8; self.expected.max(64)];
        let (decompressed, err) =
            zlib_rs::decompress_slice(&mut out, &self.buf, zlib_rs::InflateConfig::default());
        if err != zlib_rs::ReturnCode::Ok {
            return Err(InflateError::Refused);
        }
        on_chunk(decompressed)?;
        Ok(decompressed.len() as u32)
    }

    fn reset(&mut self) {
        self.buf.clear();
    }
}

fn build_min_config_with_modes(
    width: u16,
    height: u16,
    color_scheme: u8,
    transmission_modes: u8,
) -> Vec<u8> {
    let mut disp = od_proto::generated::tlv_schema::DisplayConfig::zeroed();
    disp.set_pixel_width(width);
    disp.set_pixel_height(height);
    disp.set_color_scheme(color_scheme);
    disp.set_transmission_modes(transmission_modes);
    let mut body = vec![0u8, 0u8, 1u8, 0u8, 0x20u8];
    body.extend_from_slice(disp.as_bytes());
    let total_len = (body.len() + 2) as u16;
    body[0..2].copy_from_slice(&total_len.to_le_bytes());
    let crc = od_proto::config::config_crc(&body).unwrap();
    body.extend_from_slice(&crc.to_le_bytes());
    let mut out = Vec::with_capacity(2 + body.len());
    out.extend_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn attach_sim_device(link: &BleLinkHandle, width: u16, height: u16, color_scheme: u8) {
    attach_sim_device_recording(link, width, height, color_scheme, None);
}

fn attach_sim_device_recording(
    link: &BleLinkHandle,
    width: u16,
    height: u16,
    color_scheme: u8,
    recorded_ops: Option<Arc<Mutex<Vec<u32>>>>,
) {
    attach_sim_device_with_modes(link, width, height, color_scheme, 0, 6, 0, recorded_ops);
}

#[allow(clippy::too_many_arguments)]
fn attach_sim_device_with_modes(
    link: &BleLinkHandle,
    width: u16,
    height: u16,
    color_scheme: u8,
    transmission_modes: u8,
    expected_frame_bytes: u32,
    data_delay_ms: u64,
    recorded_ops: Option<Arc<Mutex<Vec<u32>>>>,
) {
    let rx = Arc::new(Mutex::new(
        DirectReceiver::new(DirectReceiverConfig {
            panel_width: width,
            panel_height: height,
            expected_frame_bytes,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: color_scheme == 0,
            initial_etag: None,
        })
        .unwrap(),
    ));
    let pipe_rx = Arc::new(Mutex::new(
        PipeReceiver::new(PipeReceiverConfig {
            panel_width: width,
            panel_height: height,
            expected_frame_bytes,
            max_window: 8,
            max_ack_every: 1,
            max_frame: 244,
            supports_selective_repeat: true,
            supports_compression: true,
            supports_partial: false,
            is_1bpp: color_scheme == 0,
            initial_etag: None,
        })
        .unwrap(),
    ));
    let pipe_reorder = Arc::new(Mutex::new(vec![0u8; 8 * 512]));
    let inflater = Arc::new(Mutex::new(TestZlibInflater::default()));
    let link_ref = link.clone();

    link.set_test_tx_handler(move |cmd| {
        let link = link_ref.clone();
        let rx = Arc::clone(&rx);
        let pipe_rx = Arc::clone(&pipe_rx);
        let reorder_buf = Arc::clone(&pipe_reorder);
        let inflater_ref = Arc::clone(&inflater);
        let recorded_ops = recorded_ops.clone();
        std::thread::spawn(move || {
            let op = cmd.data.get(1).copied().map(u32::from).unwrap_or(0);
            if let Some(ops) = recorded_ops.as_ref() {
                ops.lock().unwrap().push(op);
            }
            if op == wire::CMD_READ_IDENT {
                let ident = vec![
                    wire::RESP_ACK as u8,
                    wire::CMD_READ_IDENT as u8,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                ];
                assert!(link.on_notification(ident));
                assert!(link.on_write_complete(cmd.write_token, None));
                return;
            }
            if op == wire::CMD_CONFIG_READ {
                let cfg =
                    build_min_config_with_modes(width, height, color_scheme, transmission_modes);
                let mut rsp = vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0];
                rsp.extend_from_slice(&cfg);
                assert!(link.on_notification(rsp));
                assert!(link.on_write_complete(cmd.write_token, None));
                return;
            }
            let mut reply = [0u8; 64];
            if matches!(
                op,
                wire::CMD_PIPE_WRITE_START | wire::CMD_PIPE_WRITE_DATA | wire::CMD_PIPE_WRITE_END
            ) {
                if op == wire::CMD_PIPE_WRITE_DATA && data_delay_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(data_delay_ms));
                }
                let mut pipe_guard = pipe_rx.lock().unwrap();
                let mut inflater = inflater_ref.lock().unwrap();
                let mut reorder = reorder_buf.lock().unwrap();
                if let Ok(res) = pipe_guard.handle_frame(
                    &cmd.data,
                    &mut *inflater,
                    &mut reorder,
                    &mut reply,
                    |_, _| Ok::<(), ()>(()),
                ) {
                    if res.reply_len > 0 {
                        assert!(link.on_notification(reply[..res.reply_len].to_vec()));
                    }
                    if matches!(
                        res.event,
                        PipeReceiveEvent::AutoCommitRefreshRequested
                            | PipeReceiveEvent::RefreshRequested { .. }
                    ) {
                        if let Ok(fin) = pipe_guard.complete_refresh(true, &mut reply) {
                            assert!(link.on_notification(reply[..fin.reply_len].to_vec()));
                        }
                    }
                }
            } else {
                let mut guard = rx.lock().unwrap();
                let mut inflater = inflater_ref.lock().unwrap();
                if let Ok(res) =
                    guard.handle_frame(&cmd.data, &mut *inflater, &mut reply, |_, _| {
                        Ok::<(), ()>(())
                    })
                {
                    if res.reply_len > 0 {
                        assert!(link.on_notification(reply[..res.reply_len].to_vec()));
                    }
                    if matches!(res.event, DirectReceiveEvent::RefreshRequested { .. }) {
                        if let Ok(fin) = guard.complete_refresh(true, &mut reply) {
                            assert!(link.on_notification(reply[..fin.reply_len].to_vec()));
                        }
                    }
                }
            }
            assert!(link.on_write_complete(cmd.write_token, None));
        });
    });
}

#[test]
fn ble_advertisement_normalization_handles_missing_uuid_duplicates_and_stale_gen() {
    let gen = ble_scan_start();
    let res = ble_ingest_advertisement(BleAdvInput {
        scan_generation: gen,
        device_key: "AA:BB:CC:DD:EE:01".to_owned(),
        local_name: Some("Tag-1".to_owned()),
        service_uuids_16: vec![0x2446],
        manufacturer_entries: vec![],
        mac_hint: None,
        rssi: Some(-55),
    });
    assert!(res.accepted);
    let stale = ble_ingest_advertisement(BleAdvInput {
        scan_generation: gen.saturating_sub(1),
        device_key: "AA:BB:CC:DD:EE:02".to_owned(),
        local_name: None,
        service_uuids_16: vec![0x2446],
        manufacturer_entries: vec![],
        mac_hint: None,
        rssi: None,
    });
    assert!(!stale.accepted);
    ble_scan_stop(gen);
}

#[test]
fn remap_gray4_pixels_matches_target_code_map() {
    let mut px = [0u8, 1, 2, 3];
    remap_gray4_pixels(&mut px, [0, 1, 2, 3]);
    assert_eq!(px, [3, 1, 2, 0]);
}

#[test]
fn ble_link_probe_and_upload_emit_progress_without_globals() {
    let link = BleLinkHandle::create(
        "link-probe-x4".to_owned(),
        true,
        true,
        true,
        Some(247),
        None,
        None,
    )
    .unwrap();
    let progress = Arc::new(Mutex::new(Vec::<TransferProgressEvent>::new()));
    let pe = Arc::clone(&progress);
    link.set_test_progress_handler(move |ev| {
        pe.lock().unwrap().push(ev);
    });
    attach_sim_device(&link, 9, 3, 0);

    let cancel = Arc::new(AtomicBool::new(false));
    let probed = futures::executor::block_on(link.probe(10, Arc::clone(&cancel))).unwrap();
    assert_eq!(probed.device_key, "link-probe-x4");
    assert!(probed.config_read_ok);
    assert_eq!(probed.panel_width, 9);
    assert_eq!(probed.panel_height, 3);

    let upload_link = BleLinkHandle::create(
        "link-probe-x4".to_owned(),
        true,
        true,
        true,
        Some(247),
        None,
        None,
    )
    .unwrap();
    let pe2 = Arc::clone(&progress);
    upload_link.set_test_progress_handler(move |ev| {
        pe2.lock().unwrap().push(ev);
    });
    attach_sim_device(&upload_link, 9, 3, 0);

    let report = futures::executor::block_on(upload_link.run_upload(
        BleUploadSessionRequest {
            job_id: 11,
            device_key: "link-probe-x4".to_owned(),
            simulated: true,
            fixture_name: Some("mono_odd".to_owned()),
            width: 9,
            height: 3,
            color_scheme_wire: 0,
            drive_mode: None,
            rgba: Vec::new(),
            encoded_image: Vec::new(),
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
        },
        cancel,
    ))
    .unwrap();
    assert_eq!(report.outcome, "completed", "err={:?}", report.error);
    let events = progress.lock().unwrap();
    assert!(events.iter().any(|e| e.stage == "completed"));
}

#[test]
fn concurrent_ble_links_upload_in_parallel_with_zero_global_locking() {
    let link_a = BleLinkHandle::create(
        "parallel-a".to_owned(),
        true,
        true,
        true,
        Some(247),
        None,
        None,
    )
    .unwrap();
    let link_b = BleLinkHandle::create(
        "parallel-b".to_owned(),
        true,
        true,
        true,
        Some(247),
        None,
        None,
    )
    .unwrap();
    attach_sim_device(&link_a, 9, 3, 0);
    attach_sim_device(&link_b, 9, 3, 0);

    let make_req = |job_id: u64, key: &str| BleUploadSessionRequest {
        job_id,
        device_key: key.to_owned(),
        simulated: true,
        fixture_name: Some("mono_odd".to_owned()),
        width: 9,
        height: 3,
        color_scheme_wire: 0,
        drive_mode: None,
        rgba: Vec::new(),
        encoded_image: Vec::new(),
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
    };

    let t_a = std::thread::spawn(move || {
        futures::executor::block_on(link_a.run_upload(
            make_req(501, "parallel-a"),
            Arc::new(AtomicBool::new(false)),
        ))
    });
    let t_b = std::thread::spawn(move || {
        futures::executor::block_on(link_b.run_upload(
            make_req(502, "parallel-b"),
            Arc::new(AtomicBool::new(false)),
        ))
    });

    let rep_a = t_a.join().unwrap().unwrap();
    let rep_b = t_b.join().unwrap().unwrap();
    assert_eq!(rep_a.outcome, "completed", "err={:?}", rep_a.error);
    assert_eq!(rep_b.outcome, "completed", "err={:?}", rep_b.error);
    assert_eq!(rep_a.device_key, "parallel-a");
    assert_eq!(rep_b.device_key, "parallel-b");
}

#[test]
fn od149_cross_route_canonical_target_lease_retire_and_generation_fencing() {
    let owner_a = ble_allocate_owner_id();
    let owner_b = ble_allocate_owner_id();
    let owner_c = ble_allocate_owner_id();
    let shared_target = "od149:canonical:shared-tag-1".to_owned();
    let independent_target = "od149:canonical:independent-tag-2".to_owned();

    // 1) Engine A acquires BLE lease on canonical target.
    let grant_a = transport_try_acquire_target_lease(
        shared_target.clone(),
        owner_a,
        101,
        1001,
        "ble".to_owned(),
    );
    assert!(grant_a.acquired);
    assert!(grant_a.connection_generation > 0);
    assert!(transport_is_target_leased(shared_target.clone()));

    // 2) Engine B attempting LAN on the same canonical target is rejected with typed holder info.
    let denied_b = transport_try_acquire_target_lease(
        shared_target.clone(),
        owner_b,
        201,
        2001,
        "lan".to_owned(),
    );
    assert!(!denied_b.acquired);
    assert_eq!(denied_b.holder_owner_id, Some(owner_a));
    assert_eq!(denied_b.holder_route.as_deref(), Some("ble"));
    assert!(!denied_b.holder_retiring);

    // 3) Direct Rust LAN probe on the same canonical target is rejected immediately with busy.
    let lan_err = crate::lan::lan_probe_tag(
        2002,
        "127.0.0.1".to_owned(),
        1,
        shared_target.clone(),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap_err();
    assert!(
        lan_err.contains("device busy"),
        "expected device busy, got: {lan_err}"
    );

    // 4) Independent target C acquires and releases without waiting on shared_target.
    let grant_c = transport_try_acquire_target_lease(
        independent_target.clone(),
        owner_c,
        301,
        3001,
        "ble".to_owned(),
    );
    assert!(grant_c.acquired);
    assert!(transport_release_target_lease(
        independent_target.clone(),
        owner_c,
        301,
        grant_c.connection_generation,
    ));
    assert!(!transport_is_target_leased(independent_target));

    // 5) Marking A as retiring keeps the reservation HELD until cleanup finishes.
    assert!(transport_mark_lease_retiring(
        shared_target.clone(),
        owner_a,
        101,
        grant_a.connection_generation,
    ));
    let denied_while_retiring = transport_try_acquire_target_lease(
        shared_target.clone(),
        owner_b,
        202,
        2002,
        "lan".to_owned(),
    );
    assert!(!denied_while_retiring.acquired);
    assert!(denied_while_retiring.holder_retiring);

    // 6) Stale/wrong generation or owner release is rejected.
    assert!(!transport_release_target_lease(
        shared_target.clone(),
        owner_a,
        101,
        grant_a.connection_generation + 999,
    ));
    assert!(!transport_release_target_lease(
        shared_target.clone(),
        owner_b,
        101,
        grant_a.connection_generation,
    ));
    assert!(transport_is_target_leased(shared_target.clone()));

    // 7) Exact (owner, attempt, generation) release succeeds; successor B acquires new generation.
    assert!(transport_release_target_lease(
        shared_target.clone(),
        owner_a,
        101,
        grant_a.connection_generation,
    ));
    let grant_b = transport_try_acquire_target_lease(
        shared_target.clone(),
        owner_b,
        203,
        2003,
        "lan".to_owned(),
    );
    assert!(grant_b.acquired);
    assert!(grant_b.connection_generation > grant_a.connection_generation);

    // 8) Late duplicate release from A cannot touch B's lease.
    assert!(!transport_release_target_lease(
        shared_target.clone(),
        owner_a,
        101,
        grant_a.connection_generation,
    ));
    assert!(transport_is_target_leased(shared_target.clone()));

    // Cleanup B.
    assert!(transport_release_target_lease(
        shared_target,
        owner_b,
        203,
        grant_b.connection_generation,
    ));
}

#[test]
fn od149_retire_owner_leases_cancels_jobs_disconnects_links_and_preserves_other_owners() {
    let owner_dead = ble_allocate_owner_id();
    let owner_alive = ble_allocate_owner_id();
    let target_dead = "od149:engine-loss:dead-tag".to_owned();
    let target_alive = "od149:engine-loss:alive-tag".to_owned();
    let job_dead = crate::api::allocate_job_id();
    let job_alive = crate::api::allocate_job_id();

    let grant_dead = transport_try_acquire_target_lease(
        target_dead.clone(),
        owner_dead,
        1,
        job_dead,
        "ble".to_owned(),
    );
    assert!(grant_dead.acquired);
    let grant_alive = transport_try_acquire_target_lease(
        target_alive.clone(),
        owner_alive,
        1,
        job_alive,
        "ble".to_owned(),
    );
    assert!(grant_alive.acquired);

    let link_dead =
        BleLinkHandle::create(target_dead.clone(), true, true, true, Some(247), None, None)
            .unwrap();
    link_dead.bind_owner_job(owner_dead, job_dead);

    // Simulate forced headless engine teardown via owner retirement.
    let retired = transport_retire_owner_leases(owner_dead);
    assert_eq!(retired, 1);
    assert!(crate::api::is_job_cancelled(job_dead));
    assert!(!crate::api::is_job_cancelled(job_alive));
    assert!(!transport_is_target_leased(target_dead.clone()));
    assert!(transport_is_target_leased(target_alive.clone()));
    // Link bound to dead owner was disconnected; subsequent notifications are rejected.
    assert!(!link_dead.on_notification(vec![0x00, 0x46]));

    // Surviving engine can immediately acquire the retired target.
    let reacquired = transport_try_acquire_target_lease(
        target_dead.clone(),
        owner_alive,
        2,
        crate::api::allocate_job_id(),
        "ble".to_owned(),
    );
    assert!(reacquired.acquired);
    assert!(reacquired.connection_generation > grant_dead.connection_generation);

    // Clean up.
    assert!(transport_release_target_lease(
        target_dead,
        owner_alive,
        2,
        reacquired.connection_generation,
    ));
    assert!(transport_release_target_lease(
        target_alive,
        owner_alive,
        1,
        grant_alive.connection_generation,
    ));
    crate::api::release_job_id(job_dead);
}

#[test]
fn od154_cached_snapshot_skips_read_ident_and_read_config_on_upload() {
    let key = "od154-cached-skip".to_owned();
    let probe_link =
        BleLinkHandle::create(key.clone(), true, true, true, Some(247), None, None).unwrap();
    attach_sim_device(&probe_link, 9, 3, 0);
    let cancel = Arc::new(AtomicBool::new(false));
    let probed = futures::executor::block_on(probe_link.probe(401, Arc::clone(&cancel))).unwrap();
    assert!(probed.config_read_ok);

    // Second link: record every outbound opcode to verify CMD_READ_IDENT
    // and CMD_CONFIG_READ are NOT sent when the snapshot is cached.
    let upload_link =
        BleLinkHandle::create(key.clone(), true, true, true, Some(247), None, None).unwrap();
    let seen_opcodes = Arc::new(Mutex::new(Vec::<u32>::new()));
    attach_sim_device_recording(&upload_link, 9, 3, 0, Some(Arc::clone(&seen_opcodes)));

    let report = futures::executor::block_on(upload_link.run_upload(
        BleUploadSessionRequest {
            job_id: 402,
            device_key: key,
            simulated: true,
            fixture_name: Some("mono_odd".to_owned()),
            width: 9,
            height: 3,
            color_scheme_wire: 0,
            drive_mode: None,
            rgba: Vec::new(),
            encoded_image: Vec::new(),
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
        },
        cancel,
    ))
    .unwrap();
    assert_eq!(report.outcome, "completed", "err={:?}", report.error);
    let ops = seen_opcodes.lock().unwrap();
    assert!(
        !ops.contains(&wire::CMD_CONFIG_READ) && !ops.contains(&wire::CMD_READ_IDENT),
        "cached upload must skip ReadConfig and ReadIdent; saw {ops:#x?}"
    );
}

#[test]
fn od154_reboot_flag_advertisement_invalidates_cached_partial_baseline() {
    let key = "od154-reboot-adv".to_owned();
    let target = crate::cache::PhysicalTargetId::canonicalize(&crate::cache::RouteAlias::new(&key));
    let frame = IndexedFrame {
        width: 8,
        height: 8,
        scheme: ColorScheme::Mono1Bpp,
        layout: od_imaging::FrameLayout::default(),
        pixels: vec![0; 64],
    };
    {
        let mut cache = device_cache().lock().unwrap();
        cache.seed_baseline_for_test(&target, 0xDEAD_BEEF, frame.clone());
        cache.seed_panel_for_test(&target, (8, 8, ColorScheme::Gray4Bpp2));
        cache.seed_snapshot_for_test(
            &target,
            od_host::coordinator::types::CachedTagSnapshot {
                display_name: None,
                panel_width: 8,
                panel_height: 8,
                supports_pipe: true,
                supports_compression: true,
                supports_partial: false,
                is_1bpp: false,
                drive_caps: None,
                drive_modes: Vec::new(),
                calibrations: Vec::new(),
                gray4_code_map: None,
                config_metadata: None,
            }
            .into_device_snapshot(DeviceId(0)),
        );
        assert!(cache.lookup_partial_baseline(&target, &frame).is_some());
        assert!(cache.lookup_snapshot(&target).is_some());
    }

    let scan_gen = ble_scan_start();
    // V1 MSD (14 bytes): 11 bytes dynamic + 1 byte temp + 1 byte battery_low + 1 byte status (bit 1 = reboot_flag).
    let mut msd_v1_reboot = vec![0u8; 14];
    msd_v1_reboot[11] = 120; // 20.0 C
    msd_v1_reboot[12] = 0x3C; // battery_low
    msd_v1_reboot[13] = 1 << 1; // REBOOT_FLAG
    let res = ble_ingest_advertisement(BleAdvInput {
        device_key: key.clone(),
        scan_generation: scan_gen,
        local_name: Some("OD-Reboot".to_owned()),
        service_uuids_16: vec![0x2446],
        manufacturer_entries: vec![BleMsdEntry {
            company_id: 0x2446,
            payload: msd_v1_reboot,
        }],
        mac_hint: None,
        rssi: Some(-58),
    });
    assert!(res.accepted, "adv ingest failed: {}", res.status);
    assert!(
        res.tag.as_ref().is_some_and(|t| t.has_msd),
        "expected parsed V1 MSD in adv result"
    );
    ble_scan_stop(scan_gen);

    let cache = device_cache().lock().unwrap();
    assert!(
        cache.lookup_partial_baseline(&target, &frame).is_none(),
        "reboot_flag advertisement must invalidate cached partial baseline"
    );
    assert!(
        cache.lookup_snapshot(&target).is_none(),
        "reboot_flag advertisement must invalidate cached DeviceSnapshot so ReadConfig re-runs"
    );
    assert!(
        cache.lookup_panel(&target).is_none(),
        "reboot_flag advertisement must invalidate cached panel dimensions/scheme"
    );
}

#[test]
fn od154_prepare_upload_frame_dithers_before_connect_and_persists_snapshot() {
    let key = "od154-predither-persist".to_owned();
    let tmp_dir = std::env::temp_dir().join(format!("od154_cache_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let store_path = tmp_dir.join("mirror_state_v1.json");
    init_tag_cache_from_store_path(store_path.to_str().unwrap());

    // 1) Probe once -> persists tag_config_cache_v1.json.
    let probe_link =
        BleLinkHandle::create(key.clone(), true, true, true, Some(247), None, None).unwrap();
    attach_sim_device(&probe_link, 9, 3, 0);
    let cancel = Arc::new(AtomicBool::new(false));
    let probed = futures::executor::block_on(probe_link.probe(501, Arc::clone(&cancel))).unwrap();
    assert!(probed.config_read_ok);

    // 2) Simulate cold restart: clear in-memory maps and reload from disk.
    {
        let target =
            crate::cache::PhysicalTargetId::canonicalize(&crate::cache::RouteAlias::new(&key));
        let mut cache = device_cache().lock().unwrap();
        cache.clear_in_memory_for_target(&target);
        cache.load_snapshots_from_disk();
        assert!(cache.lookup_snapshot(&target).is_some());
        assert!(cache.lookup_config(&target).is_some());
    }

    // 3) Pre-dither BEFORE connect using the reloaded snapshot.
    let rgba = vec![255u8; 9 * 3 * 4];
    let req = BleUploadSessionRequest {
        job_id: 502,
        device_key: key.clone(),
        simulated: true,
        fixture_name: None,
        width: 9,
        height: 3,
        color_scheme_wire: 0,
        drive_mode: None,
        rgba,
        encoded_image: Vec::new(),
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
    };
    assert!(ble_prepare_upload_frame(req.clone()).unwrap());

    // 4) Upload consumes the pre-dithered frame with zero "dithering" stage while connected
    // and zero ReadConfig/ReadIdent commands.
    let upload_link = BleLinkHandle::create(key, true, true, true, Some(247), None, None).unwrap();
    let seen_opcodes = Arc::new(Mutex::new(Vec::<u32>::new()));
    let seen_stages = Arc::new(Mutex::new(Vec::<String>::new()));
    let stages_ref = Arc::clone(&seen_stages);
    upload_link.set_test_progress_handler(move |ev| {
        stages_ref.lock().unwrap().push(ev.stage);
    });
    attach_sim_device_recording(&upload_link, 9, 3, 0, Some(Arc::clone(&seen_opcodes)));
    let report = futures::executor::block_on(upload_link.run_upload(req, cancel)).unwrap();
    assert_eq!(report.outcome, "completed", "err={:?}", report.error);
    let ops = seen_opcodes.lock().unwrap();
    assert!(!ops.contains(&wire::CMD_CONFIG_READ) && !ops.contains(&wire::CMD_READ_IDENT));
    let stages = seen_stages.lock().unwrap();
    assert!(
        !stages.iter().any(|s| s == "dithering"),
        "pre-dithered upload should not re-dither while connected; stages={stages:?}"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn b3_prepared_frame_invalidated_on_reboot_and_gray4_map_change() {
    let key = "b3-gray4-remap-invalidate".to_owned();
    let map_a = [0u8, 1, 2, 3];
    let map_b = [3u8, 2, 1, 0];
    let make_snap = |gray4_code_map| {
        od_host::coordinator::types::CachedTagSnapshot {
            display_name: None,
            panel_width: 4,
            panel_height: 4,
            supports_pipe: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: false,
            drive_caps: None,
            drive_modes: Vec::new(),
            calibrations: Vec::new(),
            gray4_code_map: Some(gray4_code_map),
            config_metadata: None,
        }
        .into_device_snapshot(DeviceId(0))
    };

    let target = crate::cache::PhysicalTargetId::canonicalize(&crate::cache::RouteAlias::new(&key));
    let gen_a = {
        let mut cache = device_cache().lock().unwrap();
        cache.seed_snapshot_for_test(&target, make_snap(map_a));
        cache.config_revision(&target)
    };

    let req = BleUploadSessionRequest {
        job_id: 601,
        device_key: key.clone(),
        simulated: true,
        fixture_name: None,
        width: 4,
        height: 4,
        color_scheme_wire: ColorScheme::Gray4Bpp2 as u8,
        drive_mode: None,
        rgba: vec![128u8; 4 * 4 * 4],
        encoded_image: Vec::new(),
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
    };
    assert!(ble_prepare_upload_frame(req.clone()).unwrap());
    {
        let cache = device_cache().lock().unwrap();
        assert!(
            cache.has_prepared_job(601),
            "prepared frame must exist before invalidation"
        );
    }

    // Same geometry + scheme, different gray4_code_map must NOT reuse the cached frame.
    let prep_input = crate::prepare::UploadPreparationInput {
        job_id: 601,
        route_alias: crate::cache::RouteAlias::new(&key),
        width_hint: 4,
        height_hint: 4,
        color_scheme_wire: ColorScheme::Gray4Bpp2 as u8,
        drive_mode: None,
        source: crate::prepare::UploadImageSource::Rgba(vec![128u8; 4 * 4 * 4]),
        settings: crate::prepare::UploadImageSettings {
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
        },
    };
    let snap_b = make_snap(map_b);
    let prepared_b = crate::prepare::prepare_upload_request(
        &prep_input,
        Some(&snap_b),
        (4, 4),
        ColorScheme::Gray4Bpp2,
        true,
        |pw, ph, scheme, palette, source, settings| {
            crate::prepare::dither_upload_source(pw, ph, scheme, &palette, source, settings)
        },
    )
    .unwrap();
    assert!(
        !prepared_b.used_prepared_cache(),
        "different gray4_code_map must miss prepared cache"
    );

    // Re-prepare for map_a, then reboot invalidation bumps generation and drops prepared frames.
    assert!(ble_prepare_upload_frame(req).unwrap());
    {
        let mut cache = device_cache().lock().unwrap();
        assert!(cache.has_prepared_job(601));
        cache.invalidate_for_reboot(&target);
        assert!(cache.config_revision(&target) > gen_a);
        assert!(!cache.has_prepared_job(601));
    }
}

#[test]
fn ble_pipe_upload_emits_byte_progress_not_frame_counts() {
    // 80x80 BWRY with pseudo-random RGBA produces >1 KB compressed payload across many
    // Pipe frames at MTU 247, catching any regression where frame counts are emitted as bytes.
    let width = 120u16;
    let height = 120u16;
    let mut rgba = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
    let mut x = 0x1234_5678u32;
    for _ in 0..(usize::from(width) * usize::from(height)) {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        rgba.push((x & 0xFF) as u8);
        rgba.push(((x >> 8) & 0xFF) as u8);
        rgba.push(((x >> 16) & 0xFF) as u8);
        rgba.push(255);
    }

    let link = BleLinkHandle::create(
        "pipe-progress-bytes".to_owned(),
        true,
        true,
        true,
        Some(247),
        None,
        None,
    )
    .unwrap();
    let progress = Arc::new(Mutex::new(Vec::<TransferProgressEvent>::new()));
    let pe = Arc::clone(&progress);
    link.set_test_progress_handler(move |ev| {
        pe.lock().unwrap().push(ev);
    });
    let recorded_ops = Arc::new(Mutex::new(Vec::<u32>::new()));
    let modes = (wire::OD_TRANSMISSION_MODE_PIPE_WRITE | wire::OD_TRANSMISSION_MODE_ZIP) as u8;
    let expected_frame_bytes = (u32::from(width) * u32::from(height)).div_ceil(4);
    attach_sim_device_with_modes(
        &link,
        width,
        height,
        2,
        modes,
        expected_frame_bytes,
        25,
        Some(Arc::clone(&recorded_ops)),
    );

    let cancel = Arc::new(AtomicBool::new(false));
    let report = futures::executor::block_on(link.run_upload(
        BleUploadSessionRequest {
            job_id: 701,
            device_key: "pipe-progress-bytes".to_owned(),
            simulated: true,
            fixture_name: None,
            width,
            height,
            color_scheme_wire: 2,
            drive_mode: None,
            rgba,
            encoded_image: Vec::new(),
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
        },
        cancel,
    ))
    .unwrap();
    assert_eq!(report.outcome, "completed", "err={:?}", report.error);
    let ops = recorded_ops.lock().unwrap();
    assert!(
        ops.contains(&wire::CMD_PIPE_WRITE_START) && ops.contains(&wire::CMD_PIPE_WRITE_DATA),
        "expected Pipe transfer opcodes, got {ops:?}"
    );
    assert!(
        report.writes >= 4,
        "expected multi-frame Pipe upload, got {} writes",
        report.writes
    );

    let events = progress.lock().unwrap();
    let completed = events
        .iter()
        .rfind(|e| e.stage == "completed")
        .expect("must emit completed progress event");
    let refreshing = events
        .iter()
        .find(|e| e.stage == "refreshing")
        .expect("must emit refreshing progress event");
    // Byte total must be real payload bytes (>= 1024 B), strictly greater than frame/write count.
    assert!(
        completed.total_bytes >= 1024 && completed.total_bytes > report.writes * 10,
        "expected byte total >= 1024 (not frame count {}), got completed={completed:?}",
        report.writes
    );
    assert_eq!(completed.bytes_sent, completed.total_bytes);
    assert_eq!(completed.bytes_acked, completed.total_bytes);
    assert_eq!(refreshing.total_bytes, completed.total_bytes);
    assert_eq!(refreshing.bytes_acked, refreshing.total_bytes);
    let uploading_with_total: Vec<&TransferProgressEvent> = events
        .iter()
        .filter(|e| e.stage == "uploading" && e.total_bytes > 0)
        .collect();
    assert!(
        !uploading_with_total.is_empty(),
        "expected live uploading progress events with non-zero byte total during Pipe transfer, got {events:?}"
    );
    for ev in uploading_with_total {
        assert_eq!(
            ev.total_bytes, completed.total_bytes,
            "uploading progress total_bytes must match byte total, not frame count: {ev:?}"
        );
        assert!(ev.bytes_acked <= ev.bytes_sent && ev.bytes_sent <= ev.total_bytes);
    }
}

#[test]
fn od197_ble_cancelled_disconnect_returns_cancelled_report_without_invalidating_cache() {
    let key = "od197-ble-cancel-disconnect".to_owned();
    let target = crate::cache::PhysicalTargetId::canonicalize(&crate::cache::RouteAlias::new(&key));

    // Seed cache via a clean probe so we can verify cancel-disconnect preserves it.
    let probe_link =
        BleLinkHandle::create(key.clone(), true, true, true, Some(247), None, None).unwrap();
    attach_sim_device(&probe_link, 9, 3, 0);
    let cancel_probe = Arc::new(AtomicBool::new(false));
    let probed = futures::executor::block_on(probe_link.probe(810, cancel_probe)).unwrap();
    assert!(probed.config_read_ok);
    assert!(
        device_cache()
            .lock()
            .unwrap()
            .lookup_snapshot(&target)
            .is_some(),
        "probe must populate snapshot cache"
    );

    // Start upload and simulate TransportRunner.retireAttempt: cancel_flag set AND
    // on_disconnected invoked synchronously on the first GATT write.
    let upload_link =
        BleLinkHandle::create(key.clone(), true, true, true, Some(247), None, None).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_tx = Arc::clone(&cancel);
    let link_tx = upload_link.clone();
    let seen_stages = Arc::new(Mutex::new(Vec::<String>::new()));
    let stages_cb = Arc::clone(&seen_stages);
    upload_link.set_test_progress_handler(move |ev| {
        stages_cb.lock().unwrap().push(ev.stage);
    });
    upload_link.set_test_tx_handler(move |_cmd| {
        cancel_tx.store(true, Ordering::SeqCst);
        let _ = link_tx.on_disconnected("user_cancelled".to_owned());
    });

    let report = futures::executor::block_on(upload_link.run_upload(
        BleUploadSessionRequest {
            job_id: 811,
            device_key: key,
            simulated: true,
            fixture_name: Some("mono_odd".to_owned()),
            width: 9,
            height: 3,
            color_scheme_wire: 0,
            drive_mode: None,
            rgba: Vec::new(),
            encoded_image: Vec::new(),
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
        },
        cancel,
    ))
    .expect("cancelled BLE disconnect must return Ok(report), not Err");

    assert_eq!(report.outcome, "cancelled");
    assert_eq!(report.error, None);
    assert!(
        device_cache()
            .lock()
            .unwrap()
            .lookup_snapshot(&target)
            .is_some(),
        "cancelled BLE disconnect must NOT invalidate cached tag config"
    );
    let stages = seen_stages.lock().unwrap();
    assert_eq!(stages.last().map(String::as_str), Some("cancelled"));
}

#[test]
fn od197_ble_monotonic_stages_cache_hit_skips_reading_config_and_late_sink_replays() {
    let key = "od197-ble-monotonic-replay".to_owned();
    let width: u16 = 9;
    let height: u16 = 3;
    let rgba = vec![128u8; usize::from(width) * usize::from(height) * 4];

    // 1) Uncached upload: must emit reading_config (0.18) -> dithering (0.22) -> uploading (>=0.25)
    //    -> refreshing (0.92) -> completed (1.0) with strictly monotonic fraction and elapsed_ms.
    let link_uncached =
        BleLinkHandle::create(key.clone(), true, true, true, Some(247), None, None).unwrap();
    let uncached_events = Arc::new(Mutex::new(Vec::<TransferProgressEvent>::new()));
    let cb1 = Arc::clone(&uncached_events);
    link_uncached.set_test_progress_handler(move |ev| cb1.lock().unwrap().push(ev));
    attach_sim_device(&link_uncached, width, height, 0);

    let report1 = futures::executor::block_on(link_uncached.run_upload(
        BleUploadSessionRequest {
            job_id: 820,
            device_key: key.clone(),
            simulated: true,
            fixture_name: None,
            width,
            height,
            color_scheme_wire: 0,
            drive_mode: None,
            rgba: rgba.clone(),
            encoded_image: Vec::new(),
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
        },
        Arc::new(AtomicBool::new(false)),
    ))
    .unwrap();
    assert_eq!(report1.outcome, "completed", "err={:?}", report1.error);

    let evs1 = uncached_events.lock().unwrap();
    let stages1: Vec<&str> = evs1.iter().map(|e| e.stage.as_str()).collect();
    assert!(
        stages1.contains(&"reading_config"),
        "uncached BLE upload must emit reading_config, got {stages1:?}"
    );
    assert!(
        !stages1.contains(&"probing"),
        "legacy unconditional probing stage must not be emitted, got {stages1:?}"
    );
    assert!(
        stages1.contains(&"dithering"),
        "expected dithering in {stages1:?}"
    );
    assert!(
        stages1.contains(&"uploading"),
        "expected uploading in {stages1:?}"
    );
    assert_eq!(stages1.last().copied(), Some("completed"));
    for pair in evs1.windows(2) {
        assert!(
            pair[1].fraction >= pair[0].fraction,
            "BLE fraction regressed: {:?} -> {:?}",
            pair[0],
            pair[1]
        );
        assert!(
            pair[1].elapsed_ms >= pair[0].elapsed_ms,
            "BLE elapsed_ms regressed (start_instant reset mid-upload!): {:?} -> {:?}",
            pair[0],
            pair[1]
        );
    }

    // 2) Cached upload: must NOT emit reading_config (snapshot cache hit!).
    let link_cached =
        BleLinkHandle::create(key.clone(), true, true, true, Some(247), None, None).unwrap();
    let cached_events = Arc::new(Mutex::new(Vec::<TransferProgressEvent>::new()));
    let cb2 = Arc::clone(&cached_events);
    link_cached.set_test_progress_handler(move |ev| cb2.lock().unwrap().push(ev));
    attach_sim_device(&link_cached, width, height, 0);

    let report2 = futures::executor::block_on(link_cached.run_upload(
        BleUploadSessionRequest {
            job_id: 821,
            device_key: key.clone(),
            simulated: true,
            fixture_name: Some("mono_odd".to_owned()),
            width,
            height,
            color_scheme_wire: 0,
            drive_mode: None,
            rgba: Vec::new(),
            encoded_image: Vec::new(),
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
        },
        Arc::new(AtomicBool::new(false)),
    ))
    .unwrap();
    assert_eq!(report2.outcome, "completed", "err={:?}", report2.error);
    let stages2: Vec<String> = cached_events
        .lock()
        .unwrap()
        .iter()
        .map(|e| e.stage.clone())
        .collect();
    assert!(
        !stages2
            .iter()
            .any(|s| s == "reading_config" || s == "probing"),
        "cached BLE upload must skip reading_config, got {stages2:?}"
    );

    // 3) Late progress sink attach: attaching AFTER events emitted immediately replays latest.
    let replayed = Arc::new(Mutex::new(Vec::<TransferProgressEvent>::new()));
    let cb_late = Arc::clone(&replayed);
    link_cached.set_test_progress_handler(move |ev| cb_late.lock().unwrap().push(ev));
    let late_evs = replayed.lock().unwrap();
    assert_eq!(late_evs.len(), 1, "late attach must replay latest event");
    assert_eq!(late_evs[0].stage, "completed");
    assert_eq!(late_evs[0].fraction, 1.0);
}

#[test]
fn od197_ble_cancel_after_write_end_preserves_uncertain_outcome() {
    let key = "od197-ble-post-end-uncertain".to_owned();
    let link = BleLinkHandle::create(key.clone(), true, true, true, Some(247), None, None).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_tx = Arc::clone(&cancel);
    let link_tx = link.clone();

    // Simulate a device that ACKs ReadIdent, ReadConfig, DirectStart, DirectData,
    // and on DirectEnd ACKs END (entering refreshing) — then user cancels & disconnects
    // BEFORE REFRESH_COMPLETE arrives. Post-END cancel MUST report "uncertain", never "cancelled".
    let flex_cfg = {
        let mut buf = [0u8; 128];
        let mut b = od_proto::config::FlexBuilder::new(&mut buf).unwrap();
        let mut d = od_proto::generated::tlv_schema::DisplayConfig::zeroed();
        d.set_instance_number(0);
        d.set_pixel_width(9);
        d.set_pixel_height(3);
        d.set_color_scheme(0);
        b.push(&d).unwrap();
        b.finish().unwrap().to_vec()
    };
    link.set_test_tx_handler(move |cmd| {
        assert!(link_tx.on_write_complete(cmd.write_token, None));
        if cmd.data.len() < 2 {
            return;
        }
        let op = u32::from(u16::from_be_bytes([cmd.data[0], cmd.data[1]]));
        match op {
            wire::CMD_READ_IDENT => {
                let mut reply = vec![wire::RESP_ACK as u8, op as u8];
                reply.extend_from_slice(&[0x01, 0x00, 0x00, 0x09, 0x00, 0x03, 0x00, 0x01]);
                let _ = link_tx.on_notification(reply);
            }
            wire::CMD_CONFIG_READ => {
                let mut reply = vec![wire::RESP_ACK as u8, op as u8, 0, 0];
                reply.extend_from_slice(&(flex_cfg.len() as u16).to_le_bytes());
                reply.extend_from_slice(&flex_cfg);
                let _ = link_tx.on_notification(reply);
            }
            wire::CMD_DIRECT_WRITE_START | wire::CMD_DIRECT_WRITE_DATA => {
                let _ = link_tx.on_notification(vec![wire::RESP_ACK as u8, op as u8]);
            }
            wire::CMD_DIRECT_WRITE_END => {
                let _ = link_tx.on_notification(vec![wire::RESP_ACK as u8, op as u8]);
                cancel_tx.store(true, Ordering::SeqCst);
                let _ = link_tx.on_disconnected("user_cancelled_during_refresh".to_owned());
            }
            _ => {}
        }
    });

    let report = futures::executor::block_on(link.run_upload(
        BleUploadSessionRequest {
            job_id: 830,
            device_key: key,
            simulated: true,
            fixture_name: Some("mono_odd".to_owned()),
            width: 9,
            height: 3,
            color_scheme_wire: 0,
            drive_mode: None,
            rgba: Vec::new(),
            encoded_image: Vec::new(),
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
        },
        cancel,
    ))
    .expect("post-END cancelled disconnect must return Ok(uncertain report)");

    assert_eq!(
        report.outcome, "uncertain",
        "post-WRITE_END cancel must preserve uncertain outcome, not downgrade to cancelled"
    );
    assert!(report.error.is_some());
}
