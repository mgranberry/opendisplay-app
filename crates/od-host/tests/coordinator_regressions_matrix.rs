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
fn round4_regressions_admission_smuggling_alias_migration_auto_end_reboot_and_stale_etag() {
    use od_host::coordinator::ports::{AuthOutcome, StorageKey};
    use od_host::coordinator::types::ResumeStepError;
    use od_proto::drive_modes::{InvalidationReason, PartialRect};

    // 1. resume_compound_step blocks allow_mutate=false smuggling and byte-limit bypass.
    let mut coord = Coordinator::new(
        CoordinatorConfig {
            max_retained_bytes_per_device: 32,
            ..CoordinatorConfig::default()
        },
        MemoryStorage::default(),
    );
    let mut auth = FakeAuthenticator::default();
    let hw = HardwareKey::Serial("R4-1".into());
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-r4"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw.clone()),
            target_hint: Some(FirmwareTarget::Nrf52840),
            panel_hint: Some((296, 128)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();

    // Verify passive discovery (`hardware_key: None`) does NOT downgrade verified route (#5),
    // and provisional-to-verified upgrade persists `save_verified_alias`.
    let prov_dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-prov-upgrade"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: None,
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let hw_upg = HardwareKey::Serial("UPG-1".into());
    coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-prov-upgrade"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw_upg.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    assert!(
        coord
            .storage()
            .verified_aliases
            .contains_key(&StorageKey::Hardware(hw_upg)),
        "provisional -> verified upgrade must persist save_verified_alias"
    );
    coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-prov-upgrade"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("PassiveScan".into()),
            hardware_key: None,
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let upg_snap = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == prov_dev)
        .unwrap();
    assert!(
        upg_snap.routes[0].verified,
        "passive refresh without conflict must not downgrade verified route"
    );

    let ro_caller = CallerId::new("ro");
    let j_ro = coord
        .submit_job(
            0,
            ro_caller.clone(),
            CallerPermissions {
                allow_mutate: false,
                ..CallerPermissions::default()
            },
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::AwaitNextStep],
            },
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (r_id, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(401);
    coord
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: r_id,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert_eq!(
        coord.resume_compound_step(
            2,
            &ro_caller,
            j_ro,
            Some(CompoundStep::UploadImage(upload_spec(vec![1; 8], false))),
        ),
        Err(ResumeStepError::Rejected(RejectReason::PermissionDenied))
    );
    coord
        .resume_compound_step(2, &ro_caller, j_ro, None)
        .unwrap();
    coord.step_turn(2, None, &mut auth).effects.into_vec();

    // Byte-cap enforcement in resume_compound_step for mutating caller.
    let rw_caller = CallerId::new("rw");
    let j_rw = coord
        .submit_job(
            3,
            rw_caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::AwaitNextStep],
            },
        )
        .unwrap();
    coord.step_turn(3, None, &mut auth).effects.into_vec();
    assert_eq!(
        coord.resume_compound_step(
            4,
            &rw_caller,
            j_rw,
            Some(CompoundStep::UploadImage(upload_spec(vec![1; 64], false))),
        ),
        Err(ResumeStepError::Rejected(RejectReason::DeviceBytesExceeded))
    );
    coord
        .resume_compound_step(4, &rw_caller, j_rw, None)
        .unwrap();
    coord.step_turn(4, None, &mut auth).effects.into_vec();

    // 2. Alias migration while provisional ReadConfig is active + queued (#2: no panic, queue migrates).
    let prov_active = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-migrating-live"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: None,
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let j_live = coord
        .submit_job(
            5,
            rw_caller.clone(),
            CallerPermissions::default(),
            prov_active,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let j_migrated_queued = coord
        .submit_job(
            5,
            rw_caller.clone(),
            CallerPermissions::default(),
            prov_active,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    coord.step_turn(5, None, &mut auth).effects.into_vec();
    // Reconcile `ble-migrating-live` onto `dev` (which owns `hw`) mid-connection!
    let merged = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("ble-migrating-live"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    assert_eq!(merged, dev);
    let eff = coord.step_turn(6, None, &mut auth).effects.into_vec();
    assert!(matches!(
        coord.lookup_result(6, &rw_caller, j_live),
        ResultLookup::Completed(TerminalOutcome::Disconnected { .. })
    ));
    // Queued job migrated to `dev` and immediately started on `dev`'s live connection `h1`!
    assert!(eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Transmit { device_id, .. } if *device_id == dev)));
    let w_mig = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            7,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_mig,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            8,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: vec![wire::RESP_NACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(8, &rw_caller, j_migrated_queued),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));

    // 3. Uncompressed Pipe automatic-END without host CMD_PIPE_WRITE_END (#3).
    let j_auto = coord
        .submit_job(
            9,
            rw_caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                prefer_compression: false,
                ..upload_spec(vec![0xAB; 16], false)
            }),
        )
        .unwrap();
    let eff = coord.step_turn(9, None, &mut auth).effects.into_vec();
    let w_start = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            10,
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
            11,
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
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            12,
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
    // Firmware auto-commits at total_size and sends END ACK directly (no SACK, no host END)!
    let eff = coord
        .step_turn(
            13,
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
    assert!(
        !eff.iter()
            .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })),
        "auto-END must transition to AwaitingRefresh without WrongPhase failure"
    );
    coord
        .step_turn(
            14,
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
        coord.lookup_result(14, &rw_caller, j_auto),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));

    // 4. StaleEtag NACK invalidates PartialState (#6).
    let mut seeded_ps = od_proto::drive_modes::PartialState::new();
    seeded_ps.record_full_refresh(Some(0x1111_2222));
    coord.storage_mut().save_partial_state(
        &StorageKey::Hardware(HardwareKey::Serial("R4-2".into())),
        seeded_ps,
    );
    let dev_etag = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.4.4.4"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("R4-2".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    coord.set_transfer_capabilities(
        dev_etag,
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: true,
            supports_partial: true,
            is_1bpp: true,
        },
    );
    let j_partial = coord
        .submit_job(
            15,
            rw_caller.clone(),
            CallerPermissions::default(),
            dev_etag,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                frame_bytes: vec![0xFF; 16],
                width: 8,
                height: 8,
                want_partial: true,
                partial_rect: Some(PartialRect {
                    x: 0,
                    y: 0,
                    w: 8,
                    h: 8,
                }),
                new_etag: Some(0x3333_4444),
                refresh_mode: UploadRefreshMode::Partial,
                prefer_compression: true,
                require_auth: false,
                security: DirectSecurity::Plaintext,
                drive_mode: None,
            }),
        )
        .unwrap();
    let eff = coord.step_turn(15, None, &mut auth).effects.into_vec();
    let (r_e, g_e) = find_connect(&eff);
    let h_e = ConnectionHandle(402);
    let eff = coord
        .step_turn(
            16,
            Some(CoordinatorEvent::Connected {
                device_id: dev_etag,
                route_id: r_e,
                handle: h_e,
                generation: g_e,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let w_ps = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    coord
        .step_turn(
            17,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev_etag,
                handle: h_e,
                generation: g_e,
                write_id: w_ps,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Send Pipe START NACK with OD_ERR_PIPE_START_ETAG_MISMATCH.
    coord
        .step_turn(
            18,
            Some(CoordinatorEvent::Notification {
                device_id: dev_etag,
                handle: h_e,
                generation: g_e,
                frame: vec![
                    wire::RESP_NACK as u8,
                    wire::CMD_PIPE_WRITE_START as u8,
                    wire::OD_ERR_PIPE_START_ETAG_MISMATCH as u8,
                    0,
                ],
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    coord
        .step_turn(
            19,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev_etag,
                handle: h_e,
                generation: g_e,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert_eq!(
        coord.lookup_result(19, &rw_caller, j_partial),
        ResultLookup::Completed(TerminalOutcome::Failed {
            reason: FailureReason::StaleEtag,
            outcome_uncertain: false,
            chosen_route: Some(RouteId(4)),
            attempted_routes: Vec::new()
        })
    );
    let etag_snap = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == dev_etag)
        .unwrap();
    assert_eq!(etag_snap.partial_state.displayed_etag(), None);
    assert_eq!(
        etag_snap.partial_state.last_invalidation(),
        Some(InvalidationReason::StaleEtag)
    );

    // 5. PlannedReconnect: reboot_timeout_ms (45s) is not clobbered by connect_timeout_ms (10s).
    coord
        .step_turn(
            21,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h1,
                generation: g1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();

    let j_reboot = coord
        .submit_job(
            100,
            rw_caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::PlannedReconnect {
                    new_route: None,
                    verify_identity: false,
                }],
            },
        )
        .unwrap();
    let eff = coord.step_turn(100, None, &mut auth).effects.into_vec();
    let (r_rb, g_rb1) = find_connect(&eff);
    let h_rb = ConnectionHandle(403);
    coord
        .step_turn(
            101,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: r_rb,
                handle: h_rb,
                generation: g_rb1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let eff = coord
        .step_turn(
            102,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h_rb,
                generation: g_rb1,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let g_rb2 = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Connect { generation, .. } => Some(*generation),
            _ => None,
        })
        .unwrap();
    // 20,000 ms into reboot (> 10s connect_timeout_ms, < 45s reboot_timeout_ms): still Pending!
    assert!(coord.poll_timers(20_101).is_empty());
    assert_eq!(
        coord.lookup_result(20_101, &rw_caller, j_reboot),
        ResultLookup::Pending
    );
    // Reconnect at t=25_000 succeeds!
    coord
        .step_turn(
            25_000,
            Some(CoordinatorEvent::Connected {
                device_id: dev,
                route_id: r_rb,
                handle: h_rb,
                generation: g_rb2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(25_000, &rw_caller, j_reboot),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));

    // 6. Synchronous ensure_auth failure retires link AND advances queued successor (#8).
    let mut fail_auth = FakeAuthenticator {
        immediate_outcome: Some(AuthOutcome::Failed("bad key".into())),
        started_requests: Vec::new(),
    };
    let j_sync_fail = coord
        .submit_job(
            25_001,
            rw_caller.clone(),
            CallerPermissions {
                require_auth: true,
                ..CallerPermissions::default()
            },
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let j_successor = coord
        .submit_job(
            25_001,
            rw_caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let eff = coord
        .step_turn(25_001, None, &mut fail_auth)
        .effects
        .into_vec();
    assert!(eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Disconnect { handle, .. } if *handle == h_rb)));
    let eff = coord
        .step_turn(
            25_002,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: h_rb,
                generation: g_rb2,
            }),
            &mut fail_auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord.lookup_result(25_002, &rw_caller, j_sync_fail),
        ResultLookup::Completed(TerminalOutcome::Failed {
            reason: FailureReason::AuthFailed(_),
            ..
        })
    ));
    assert!(
        eff.iter()
            .any(|e| matches!(e, CoordinatorEffect::Connect { .. })),
        "queued successor must immediately advance after auth failure teardown"
    );
    assert_eq!(
        coord.lookup_result(25_002, &rw_caller, j_successor),
        ResultLookup::Pending
    );
}

#[test]
fn stateful_random_action_fuzzer_upholds_all_invariants() {
    use od_host::coordinator::ports::AuthOutcome;
    use od_host::coordinator::types::{
        ConnectFailureKind, ConnectionGeneration, ConnectionStateSnapshot, RouteId, WriteId,
    };
    use od_proto::drive_modes::PartialRect;
    use std::collections::HashMap;

    struct Rng(u64);
    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn gen_usize(&mut self, bound: usize) -> usize {
            if bound == 0 {
                0
            } else {
                (self.next_u64() as usize) % bound
            }
        }
        fn gen_bool(&mut self) -> bool {
            (self.next_u64() & 1) != 0
        }
    }

    #[derive(Clone)]
    struct LiveConn {
        device_id: od_host::coordinator::types::DeviceId,
        route_id: RouteId,
        generation: ConnectionGeneration,
        handle: Option<ConnectionHandle>,
        writes: Vec<(WriteId, Vec<u8>)>,
        auth_req: Option<od_host::coordinator::types::AuthRequestId>,
        last_completed_opcode: Option<u8>,
    }

    let mut witness_completed = false;
    let mut witness_stale_or_rejected = false;
    let mut witness_recovery = false;
    let mut witness_two_tags = false;
    let mut witness_queue_handoff = false;

    for seed in 1..=256u64 {
        let mut rng = Rng(seed);
        let cfg = CoordinatorConfig {
            max_queued_jobs_per_device: 3,
            max_global_jobs: 5,
            max_retained_bytes_per_device: 96,
            max_global_retained_bytes: 160,
            max_completed_results: 4,
            completed_result_ttl_ms: 200,
            connect_timeout_ms: 50,
            auth_timeout_ms: 50,
            write_timeout_ms: 40,
            upload_inactivity_timeout_ms: 120,
            pipe_ack_retry_timeout_ms: 30,
            refresh_timeout_ms: 80,
            reservation_idle_timeout_ms: 60,
            reboot_timeout_ms: 150,
            recovery_timeout_ms: 70,
            cleanup_timeout_ms: 30,
            max_pending_early_notifications: 4,
            max_compound_steps: 4,
            max_concurrent_pipe_writes: 3,
            ..CoordinatorConfig::default()
        };
        let mut coord = Coordinator::new(cfg, MemoryStorage::default());
        let mut auth = if rng.gen_bool() {
            FakeAuthenticator::deferred()
        } else {
            FakeAuthenticator::always_succeed(Some(500))
        };

        let mut now_ms = 10u64;
        let mut known_devices = Vec::new();
        let mut submitted_jobs: Vec<(JobId, CallerId)> = Vec::new();
        let mut seen_terminals: HashMap<JobId, TerminalOutcome> = HashMap::new();
        let mut live_conns: Vec<LiveConn> = Vec::new();

        let record_effects = |effects: &[CoordinatorEffect],
                              seen: &mut HashMap<JobId, TerminalOutcome>,
                              conns: &mut Vec<LiveConn>| {
            for e in effects {
                match e {
                    CoordinatorEffect::JobTerminal { job_id, outcome } => {
                        let prev = seen.insert(*job_id, outcome.clone());
                        assert!(
                            prev.is_none(),
                            "seed {seed}: JobId {job_id:?} emitted JobTerminal twice!"
                        );
                    }
                    CoordinatorEffect::Connect {
                        device_id,
                        route_id,
                        generation,
                        ..
                    } => {
                        conns.push(LiveConn {
                            device_id: *device_id,
                            route_id: *route_id,
                            generation: *generation,
                            handle: None,
                            writes: Vec::new(),
                            auth_req: None,
                            last_completed_opcode: None,
                        });
                    }
                    CoordinatorEffect::Transmit {
                        device_id,
                        handle,
                        generation,
                        write_id,
                        frame,
                    } => {
                        if let Some(c) = conns.iter_mut().find(|c| {
                            c.device_id == *device_id
                                && c.generation == *generation
                                && c.handle == Some(*handle)
                        }) {
                            c.writes.push((*write_id, frame.clone()));
                        }
                    }
                    CoordinatorEffect::StartAuth {
                        device_id,
                        generation,
                        request_id,
                    } => {
                        if let Some(c) = conns
                            .iter_mut()
                            .find(|c| c.device_id == *device_id && c.generation == *generation)
                        {
                            c.auth_req = Some(*request_id);
                        }
                    }
                    CoordinatorEffect::CancelConnect {
                        device_id,
                        generation,
                    } => {
                        conns.retain(|c| {
                            !(c.device_id == *device_id && c.generation == *generation)
                        });
                    }
                    _ => {}
                }
            }
            if conns.len() > 16 {
                conns.drain(0..conns.len() - 16);
            }
        };

        let mut waiting = HashMap::new();
        for _step in 0..100 {
            let action = rng.gen_usize(10);
            match action {
                0 | 1 => {
                    // IngestDiscovery: provisional, keyed, passive refresh, conflict, or alias merge.
                    let routes = [
                        ble_route("f-ble-0"),
                        ble_route("f-ble-1"),
                        lan_route("10.77.0.1"),
                        RouteKind::WebBridge {
                            endpoint: "wss://fuzz.local".into(),
                        },
                    ];
                    let rkind = routes[rng.gen_usize(routes.len())].clone();
                    let hw = match rng.gen_usize(4) {
                        0 => None,
                        1 => Some(HardwareKey::Serial("FZ-A".into())),
                        2 => Some(HardwareKey::Serial("FZ-B".into())),
                        _ => Some(HardwareKey::MacAddress([9, 8, 7, 6, 5, 4])),
                    };
                    let target = match rng.gen_usize(3) {
                        0 => None,
                        1 => Some(FirmwareTarget::Esp32),
                        _ => Some(FirmwareTarget::Nrf52840),
                    };
                    let panel = if rng.gen_bool() {
                        Some((296, 128))
                    } else {
                        None
                    };
                    let caps = RouteCapabilities {
                        max_payload: [3, 24, 64, 244][rng.gen_usize(4)],
                        write_mode: if rng.gen_bool() {
                            WriteMode::WithResponse
                        } else {
                            WriteMode::WithoutResponse
                        },
                        supports_ordered_drain: rng.gen_bool(),
                        supports_encryption: rng.gen_bool(),
                        browser_caps: None,
                    };
                    if let Ok(id) = coord.ingest_discovery(DiscoveryObservation {
                        route_kind: rkind,
                        route_caps: caps,
                        display_name: Some("SameName".into()),
                        hardware_key: hw,
                        target_hint: target,
                        panel_hint: panel,
                        payload: DiscoveryPayload::None,
                    }) {
                        if !known_devices.contains(&id) {
                            known_devices.push(id);
                        }
                        let hk = coord.drain_housekeeping_effects();
                        record_effects(&hk, &mut seen_terminals, &mut live_conns);
                    }
                }
                2 => {
                    // SubmitJob across varied callers, permissions, routes, and specs.
                    if !known_devices.is_empty() {
                        let dev = known_devices[rng.gen_usize(known_devices.len())];
                        let caller = CallerId::new(["c0", "c1", "c2"][rng.gen_usize(3)]);
                        let perms = CallerPermissions {
                            allow_ble: rng.gen_usize(4) != 0,
                            allow_lan: rng.gen_usize(4) != 0,
                            allow_mutate: rng.gen_usize(3) != 0,
                            require_auth: rng.gen_bool(),
                        };
                        let route_sel = if rng.gen_bool() {
                            RouteSelection::Automatic
                        } else {
                            RouteSelection::Explicit(RouteId((rng.gen_usize(5) + 1) as u64))
                        };
                        let mk_upload = |rng: &mut Rng| {
                            let len = [8, 24, 48, 80][rng.gen_usize(4)];
                            let partial = rng.gen_usize(4) == 0;
                            UploadImageSpec {
                                frame_bytes: vec![0x5C; len],
                                width: 8,
                                height: 8,
                                want_partial: partial,
                                partial_rect: partial.then_some(PartialRect {
                                    x: 0,
                                    y: 0,
                                    w: 8,
                                    h: 8,
                                }),
                                new_etag: if rng.gen_bool() {
                                    Some(0xABCD_0001)
                                } else {
                                    None
                                },
                                refresh_mode: UploadRefreshMode::Full,
                                prefer_compression: rng.gen_bool(),
                                require_auth: rng.gen_bool(),
                                security: if rng.gen_usize(4) == 0 {
                                    DirectSecurity::Encrypted
                                } else {
                                    DirectSecurity::Plaintext
                                },
                                drive_mode: None,
                            }
                        };
                        let spec = match rng.gen_usize(6) {
                            0 => JobSpec::ReadConfig,
                            1 => JobSpec::ReadIdent,
                            2 => JobSpec::ReconcileState,
                            3 => JobSpec::UploadImage(mk_upload(&mut rng)),
                            _ => {
                                let count = rng.gen_usize(3) + 1;
                                let mut steps = Vec::with_capacity(count);
                                for _ in 0..count {
                                    steps.push(match rng.gen_usize(6) {
                                        0 => CompoundStep::ReadConfig,
                                        1 => CompoundStep::ReadIdent,
                                        2 => CompoundStep::AwaitNextStep,
                                        3 => CompoundStep::VerifyOrRecover {
                                            label: "chk".into(),
                                        },
                                        4 => CompoundStep::PlannedReconnect {
                                            new_route: if rng.gen_bool() {
                                                None
                                            } else {
                                                Some(lan_route("10.77.0.9"))
                                            },
                                            verify_identity: rng.gen_bool(),
                                        },
                                        _ => CompoundStep::UploadImage(mk_upload(&mut rng)),
                                    });
                                }
                                JobSpec::Compound { steps }
                            }
                        };
                        if let Ok(jid) =
                            coord.submit_job(now_ms, caller.clone(), perms, dev, route_sel, spec)
                        {
                            submitted_jobs.push((jid, caller));
                        }
                    }
                }
                3 => {
                    // ResumeCompoundStep (including adversarial smuggling attempts).
                    if !submitted_jobs.is_empty() {
                        let (jid, _) = &submitted_jobs[rng.gen_usize(submitted_jobs.len())];
                        let caller = CallerId::new(["c0", "c1", "c2"][rng.gen_usize(3)]);
                        let next = match rng.gen_usize(4) {
                            0 => None,
                            1 => Some(CompoundStep::ReadIdent),
                            2 => Some(CompoundStep::UploadImage(upload_spec(vec![9; 24], false))),
                            _ => Some(CompoundStep::UploadImage(upload_spec(vec![9; 120], true))),
                        };
                        let _ = coord.resume_compound_step(now_ms, &caller, *jid, next);
                    }
                }
                4 => {
                    // CancelJob (authorized or unauthorized).
                    if !submitted_jobs.is_empty() {
                        let (jid, _) = &submitted_jobs[rng.gen_usize(submitted_jobs.len())];
                        let caller = CallerId::new(["c0", "c1", "c2"][rng.gen_usize(3)]);
                        if let Ok(eff) = coord.cancel_job(now_ms, &caller, *jid) {
                            record_effects(&eff, &mut seen_terminals, &mut live_conns);
                        }
                    }
                }
                5 => {
                    // Clear conflicts & toggle transfer caps.
                    if !known_devices.is_empty() {
                        let dev = known_devices[rng.gen_usize(known_devices.len())];
                        if rng.gen_bool() {
                            coord.clear_provisional_conflicts(dev);
                        } else {
                            coord.set_transfer_capabilities(
                                dev,
                                TransferCapabilities {
                                    supports_pipe: rng.gen_bool(),
                                    supports_compression: rng.gen_bool(),
                                    supports_partial: rng.gen_bool(),
                                    is_1bpp: rng.gen_bool(),
                                },
                            );
                        }
                    }
                }
                6 => {
                    // Advance time (including exact deadline ties) + poll.
                    match rng.gen_usize(4) {
                        0 => {}
                        1 => {
                            if let Some(dl) = coord.next_deadline() {
                                if dl > now_ms {
                                    now_ms = dl - 1;
                                }
                            }
                        }
                        2 => {
                            if let Some(dl) = coord.next_deadline() {
                                now_ms = now_ms.max(dl);
                            }
                        }
                        _ => {
                            now_ms = now_ms.saturating_add((rng.gen_usize(80) + 1) as u64);
                        }
                    }
                    let eff = coord.step_turn(now_ms, None, &mut auth).effects.into_vec();
                    record_effects(&eff, &mut seen_terminals, &mut live_conns);

                    // Post-poll no-stranded-queue oracle!
                    for d in coord.snapshot().devices {
                        if d.active_job.is_none() && d.queued_jobs > 0 {
                            assert_eq!(
                                d.connection,
                                ConnectionStateSnapshot::CleaningUp,
                                "seed {seed}: device {:?} has {} queued jobs stranded while {:?}",
                                d.device_id,
                                d.queued_jobs,
                                d.connection
                            );
                        }
                    }
                }
                _ => {
                    // Deliver genuine or stale/reused-handle CoordinatorEvents!
                    if !live_conns.is_empty() {
                        let idx = rng.gen_usize(live_conns.len());
                        let mut c = live_conns[idx].clone();
                        // Reuse numeric handles `[1, 2]` deliberately to stress generation isolation.
                        let handle = c
                            .handle
                            .unwrap_or_else(|| ConnectionHandle((rng.gen_usize(2) + 1) as u64));
                        let ev = match rng.gen_usize(10) {
                            0 => {
                                c.handle = Some(handle);
                                live_conns[idx].handle = Some(handle);
                                CoordinatorEvent::Connected {
                                    device_id: c.device_id,
                                    route_id: c.route_id,
                                    handle,
                                    generation: c.generation,
                                }
                            }
                            1 => {
                                let kinds = [
                                    ConnectFailureKind::Transport,
                                    ConnectFailureKind::Subscription,
                                    ConnectFailureKind::PermissionDenied,
                                    ConnectFailureKind::AuthFailed,
                                    ConnectFailureKind::IdentityMismatch,
                                ];
                                CoordinatorEvent::ConnectFailed {
                                    device_id: c.device_id,
                                    route_id: c.route_id,
                                    generation: c.generation,
                                    kind: kinds[rng.gen_usize(kinds.len())],
                                    reason: "fuzz".into(),
                                }
                            }
                            2 | 3 if !c.writes.is_empty() => {
                                let w_idx = rng.gen_usize(c.writes.len());
                                let (wid, w_frame) = live_conns[idx].writes.remove(w_idx);
                                if rng.gen_usize(5) == 0 {
                                    CoordinatorEvent::WriteFailed {
                                        device_id: c.device_id,
                                        handle,
                                        generation: c.generation,
                                        write_id: wid,
                                        reason: "tx err".into(),
                                    }
                                } else {
                                    live_conns[idx].last_completed_opcode = w_frame.get(1).copied();
                                    CoordinatorEvent::WriteCompleted {
                                        device_id: c.device_id,
                                        handle,
                                        generation: c.generation,
                                        write_id: wid,
                                    }
                                }
                            }
                            4..=6 => {
                                let frames: [Vec<u8>; 11] = [
                                    vec![wire::RESP_NACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0],
                                    b"\x00\x46\x09\x05\x01\x34\x12\x28\x01\x80\x00\x02".to_vec(),
                                    pipe_start_ack_le(48),
                                    pipe_sack_le(0, u32::MAX),
                                    pipe_end_ack(),
                                    pipe_refresh_complete(),
                                    vec![
                                        wire::RESP_NACK as u8,
                                        wire::CMD_PIPE_WRITE_START as u8,
                                        wire::OD_ERR_PIPE_START_ETAG_MISMATCH as u8,
                                        0,
                                    ],
                                    vec![0x00, wire::CMD_DIRECT_WRITE_START as u8],
                                    vec![0x00, wire::CMD_DIRECT_WRITE_DATA as u8],
                                    vec![0x00, wire::CMD_DIRECT_WRITE_END as u8],
                                    vec![
                                        wire::RESP_ACK as u8,
                                        wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                                    ],
                                ];
                                let frame = if live_conns[idx].writes.is_empty() && rng.gen_bool() {
                                    match live_conns[idx].last_completed_opcode {
                                        Some(op) if op == wire::CMD_CONFIG_READ as u8 => {
                                            valid_flex_config_chunk()
                                        }
                                        Some(op) if op == wire::CMD_READ_IDENT as u8 => {
                                            b"\x00\x46\x09\x05\x01\x34\x12\x28\x01\x80\x00\x02"
                                                .to_vec()
                                        }
                                        _ => valid_flex_config_chunk(),
                                    }
                                } else {
                                    frames[rng.gen_usize(frames.len())].clone()
                                };
                                CoordinatorEvent::Notification {
                                    device_id: c.device_id,
                                    handle,
                                    generation: c.generation,
                                    frame,
                                }
                            }
                            7 => {
                                let req = c
                                    .auth_req
                                    .unwrap_or(od_host::coordinator::types::AuthRequestId(1));
                                let out = match rng.gen_usize(3) {
                                    0 => AuthOutcome::Authenticated {
                                        expires_at: Some(now_ms + 40),
                                        session_tag: 7,
                                    },
                                    1 => AuthOutcome::Authenticated {
                                        expires_at: Some(now_ms),
                                        session_tag: 8,
                                    },
                                    _ => AuthOutcome::Failed("denied".into()),
                                };
                                CoordinatorEvent::AuthCompleted {
                                    device_id: c.device_id,
                                    generation: c.generation,
                                    request_id: req,
                                    outcome: out,
                                }
                            }
                            8 => {
                                if rng.gen_bool() {
                                    CoordinatorEvent::OrderedDrainCompleted {
                                        device_id: c.device_id,
                                        handle,
                                        generation: c.generation,
                                        drain_token: od_host::coordinator::types::DrainToken(1),
                                    }
                                } else {
                                    CoordinatorEvent::ReceivePathRetired {
                                        device_id: c.device_id,
                                        handle,
                                        generation: c.generation,
                                    }
                                }
                            }
                            _ => CoordinatorEvent::Disconnected {
                                device_id: c.device_id,
                                handle,
                                generation: c.generation,
                            },
                        };
                        let remove_conn = matches!(
                            ev,
                            CoordinatorEvent::Disconnected { .. }
                                | CoordinatorEvent::ReceivePathRetired { .. }
                        );
                        let eff = coord
                            .step_turn(now_ms, Some(ev), &mut auth)
                            .effects
                            .into_vec();
                        if remove_conn {
                            live_conns.remove(idx);
                        }
                        record_effects(&eff, &mut seen_terminals, &mut live_conns);
                    }
                }
            }

            // Explicit invariant + result-lookup monotonicity check at every step!
            coord.debug_check_invariants();
            assert_eq!(
                coord.lookup_result(now_ms, &CallerId::new("fuzz"), JobId(0)),
                ResultLookup::Unknown
            );
            assert_eq!(
                coord.lookup_result(now_ms, &CallerId::new("fuzz"), JobId(u64::MAX)),
                ResultLookup::Unknown
            );
            // Independent ShadowLedger checks: terminal count <= 1 per job, owner isolation,
            // and 5 reachability witnesses across the 256-seed suite.
            let snap = coord.snapshot();
            witness_two_tags |= snap
                .devices
                .iter()
                .filter(|d| d.active_job.is_some())
                .count()
                >= 2;
            for device in &snap.devices {
                if let Some(current) = device.active_job {
                    if let Some(previous) = waiting.get(&device.device_id) {
                        witness_queue_handoff |=
                            current != *previous && seen_terminals.contains_key(previous);
                    }
                    if device.queued_jobs > 0 {
                        waiting.insert(device.device_id, current);
                    } else {
                        waiting.remove(&device.device_id);
                    }
                } else if device.queued_jobs == 0 {
                    waiting.remove(&device.device_id);
                }
            }
            if snap.devices.iter().any(|d| d.needs_reconciliation) {
                witness_recovery = true;
            }
            for outcome in seen_terminals.values() {
                if matches!(outcome, TerminalOutcome::Completed(_)) {
                    witness_completed = true;
                }
                if matches!(
                    outcome,
                    TerminalOutcome::Rejected(_) | TerminalOutcome::Cancelled { .. }
                ) {
                    witness_stale_or_rejected = true;
                }
            }
            for (jid, j_caller) in &submitted_jobs {
                let wrong_caller = CallerId::new("intruder-ledger");
                let res = coord.lookup_result(now_ms, j_caller, *jid);
                if res != ResultLookup::Expired {
                    assert_eq!(
                        coord.lookup_result(now_ms, &wrong_caller, *jid),
                        ResultLookup::Unauthorized,
                        "seed {seed}: ShadowLedger caller isolation violated for {jid:?}"
                    );
                }
                assert_ne!(
                    res,
                    ResultLookup::Unknown,
                    "seed {seed}: allocated JobId {jid:?} returned Unknown"
                );
                if let Some(expected) = seen_terminals.get(jid) {
                    match res {
                        ResultLookup::Completed(ref got) => assert_eq!(got, expected),
                        ResultLookup::Expired => {}
                        other => {
                            panic!("seed {seed}: terminal JobId {jid:?} regressed to {other:?}")
                        }
                    }
                } else {
                    assert_eq!(
                        res,
                        ResultLookup::Pending,
                        "seed {seed}: non-terminal JobId {jid:?} was {res:?}"
                    );
                }
            }
        }
    }
    assert!(witness_completed, "fuzzer must witness Completed outcome");
    assert!(
        witness_stale_or_rejected,
        "fuzzer must witness Rejected/Cancelled"
    );
    assert!(witness_recovery, "fuzzer must witness needs_reconciliation");
    assert!(
        witness_two_tags,
        "fuzzer must witness >=2 simultaneous tags"
    );
    assert!(witness_queue_handoff, "fuzzer must witness queued handoff");
}

#[test]
fn round5_regressions_reconnect_retry_recovery_barriers_alias_clock_explicit_route_and_direct_early_refusal(
) {
    use od_host::coordinator::ports::StorageKey;
    use od_host::coordinator::types::ConnectFailureKind;

    let caller = CallerId("r5".into());

    // -------------------------------------------------------------------------
    // Bugs A & B: PlannedReconnect transient ConnectFailed retries on the planned
    // route within reboot_timeout_ms (no fallback to BLE, no premature failure),
    // and both Reboot and Recovery timeouts enforce needs_reconciliation + RecoveryRecord.
    // -------------------------------------------------------------------------
    {
        let mut coord = Coordinator::new(
            CoordinatorConfig {
                connect_timeout_ms: 100,
                reboot_timeout_ms: 500,
                recovery_timeout_ms: 150,
                ..CoordinatorConfig::default()
            },
            MemoryStorage::default(),
        );
        let mut auth = FakeAuthenticator::always_succeed(None);
        let hw = HardwareKey::MacAddress([0x51, 0x52, 0x53, 0x54, 0x55, 0x56]);
        let dev = coord
            .ingest_discovery_at(
                10,
                DiscoveryObservation {
                    route_kind: lan_route("10.5.0.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: Some("R5".into()),
                    hardware_key: Some(hw.clone()),
                    target_hint: Some(FirmwareTarget::Esp32),
                    panel_hint: Some((8, 8)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        coord
            .ingest_discovery_at(
                10,
                DiscoveryObservation {
                    route_kind: ble_route("ble-r5"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(hw.clone()),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let snap = coord.snapshot();
        let lan_rid = snap.devices[0]
            .routes
            .iter()
            .find(|r| r.kind.is_lan_like())
            .unwrap()
            .route_id;

        // 1) Transient ConnectFailed during PlannedReconnect retries LAN and succeeds before reboot_deadline.
        let j_retry = coord
            .submit_job(
                10,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::PlannedReconnect {
                        new_route: None,
                        verify_identity: false,
                    }],
                },
            )
            .unwrap();
        let eff = coord.step_turn(10, None, &mut auth).effects.into_vec();
        let g1 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Connect {
                    route_id,
                    generation,
                    ..
                } => {
                    assert_eq!(*route_id, lan_rid);
                    Some(*generation)
                }
                _ => None,
            })
            .unwrap();
        let h1 = ConnectionHandle(901);
        coord
            .step_turn(
                20,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: lan_rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // Disconnect enters PlannedReconnect (reboot_deadline = 20 + 500 = 520) and issues Connect on LAN.
        let eff = coord
            .step_turn(
                30,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let g2 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Connect {
                    route_id,
                    generation,
                    ..
                } => {
                    assert_eq!(*route_id, lan_rid);
                    Some(*generation)
                }
                _ => None,
            })
            .unwrap();

        // Tag is still rebooting at t=50 -> ECONNREFUSED (Transport). Must NOT fail or fall back to BLE!
        let eff = coord
            .step_turn(
                50,
                Some(CoordinatorEvent::ConnectFailed {
                    device_id: dev,
                    route_id: lan_rid,
                    generation: g2,
                    kind: ConnectFailureKind::Transport,
                    reason: "ECONNREFUSED while rebooting".into(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            eff.is_empty(),
            "transient ConnectFailed during PlannedReconnect should stay pending without fallback: {eff:?}"
        );
        assert_eq!(
            coord.lookup_result(50, &caller, j_retry),
            ResultLookup::Pending
        );

        // Next poll at t=300 (past reconnect_retry_backoff_ms=250, before reboot_deadline=520) retries LAN!
        let eff = coord.step_turn(300, None, &mut auth).effects.into_vec();
        let g3 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Connect {
                    route_id,
                    generation,
                    ..
                } => {
                    assert_eq!(*route_id, lan_rid, "must retry planned LAN route, not BLE");
                    Some(*generation)
                }
                _ => None,
            })
            .unwrap();
        let h3 = ConnectionHandle(903);
        let eff = coord
            .step_turn(
                250,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: lan_rid,
                    handle: h3,
                    generation: g3,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::JobTerminal {
                job_id,
                outcome: TerminalOutcome::Completed(_),
            } if *job_id == j_retry
        )));

        // 2) PlannedReconnect expiring at reboot_deadline emits TimedOut { Reboot, outcome_uncertain: true },
        //    sets needs_reconciliation = true, and saves a RecoveryRecord under Hardware key.
        let j_reboot_exp = coord
            .submit_job(
                300,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::PlannedReconnect {
                        new_route: None,
                        verify_identity: false,
                    }],
                },
            )
            .unwrap();
        let _ = coord.step_turn(300, None, &mut auth).effects.into_vec(); // starts PlannedReconnect on connected h3, reboot_deadline = 800
        let eff = coord.step_turn(800, None, &mut auth).effects.into_vec();
        // Link was still Connected while awaiting Disconnect; retire_link_and_finish starts CleaningUp.
        assert!(eff
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::RetireReceivePath { .. })));
        let eff = coord
            .step_turn(
                810,
                Some(CoordinatorEvent::ReceivePathRetired {
                    device_id: dev,
                    handle: h3,
                    generation: g3,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::JobTerminal {
                job_id,
                outcome: TerminalOutcome::TimedOut {
                    phase: TimeoutPhase::Reboot,
                    outcome_uncertain: true,
        ..
                },
            } if *job_id == j_reboot_exp
        )));
        assert!(coord.snapshot().devices[0].needs_reconciliation);
        assert!(
            !coord
                .storage()
                .load_recovery_records(&StorageKey::Hardware(hw.clone()))
                .is_empty(),
            "Reboot timeout must persist RecoveryRecord"
        );
        assert_eq!(
            coord.submit_job(
                820,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![1; 16], false)),
            ),
            Err(RejectReason::NeedsReconciliation)
        );

        // 3) VerifyOrRecover timeout emits TimedOut { Recovery, outcome_uncertain: true } and
        //    preserves needs_reconciliation + RecoveryRecord.
        let j_rec_exp = coord
            .submit_job(
                900,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::VerifyOrRecover {
                        label: "post-reboot".into(),
                    }],
                },
            )
            .unwrap();
        let eff = coord.step_turn(900, None, &mut auth).effects.into_vec();
        let g4 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Connect { generation, .. } => Some(*generation),
                _ => None,
            })
            .unwrap();
        let h4 = ConnectionHandle(904);
        let eff = coord
            .step_turn(
                910,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: lan_rid,
                    handle: h4,
                    generation: g4,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w4 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        coord
            .step_turn(
                915,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                    write_id: w4,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // recovery_timeout_ms = 150 -> expires at 910 + 150 = 1060.
        let _ = coord.step_turn(1060, None, &mut auth).effects.into_vec();
        let eff = coord
            .step_turn(
                1065,
                Some(CoordinatorEvent::ReceivePathRetired {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::JobTerminal {
                job_id,
                outcome: TerminalOutcome::TimedOut {
                    phase: TimeoutPhase::Recovery,
                    outcome_uncertain: true,
        ..
                },
            } if *job_id == j_rec_exp
        )));
        assert!(coord.snapshot().devices[0].needs_reconciliation);
        assert!(
            coord
                .storage()
                .load_recovery_records(&StorageKey::Hardware(hw))
                .len()
                >= 2
        );
    }

    // -------------------------------------------------------------------------
    // Bugs C & D: Alias migration at high monotonic clock (now_ms = 1_000_000 > TTL)
    // records accurate timestamps (no premature TTL expiry) AND preserves Explicit
    // BLE route selection instead of silently rewriting to Automatic (LAN).
    // -------------------------------------------------------------------------
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let t_now = 1_000_000u64; // > default completed_result_ttl_ms (300_000)

        let prov_id = coord
            .ingest_discovery_at(
                t_now,
                DiscoveryObservation {
                    route_kind: ble_route("ble-explicit"),
                    route_caps: RouteCapabilities::default(),
                    display_name: Some("Dual".into()),
                    hardware_key: None,
                    target_hint: Some(FirmwareTarget::Esp32),
                    panel_hint: Some((8, 8)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let ble_rid = coord.snapshot().devices[0].routes[0].route_id;

        let hw = HardwareKey::MacAddress([0x61, 0x62, 0x63, 0x64, 0x65, 0x66]);
        let canon_id = coord
            .ingest_discovery_at(
                t_now,
                DiscoveryObservation {
                    route_kind: lan_route("10.6.0.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: Some("Dual".into()),
                    hardware_key: Some(hw.clone()),
                    target_hint: Some(FirmwareTarget::Esp32),
                    panel_hint: Some((8, 8)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();

        // Active job on prov_id + queued job explicitly pinned to BLE ble_rid.
        let j_active = coord
            .submit_job(
                t_now,
                caller.clone(),
                CallerPermissions::default(),
                prov_id,
                RouteSelection::Explicit(ble_rid),
                JobSpec::ReadIdent,
            )
            .unwrap();
        let j_queued_ble = coord
            .submit_job(
                t_now,
                caller.clone(),
                CallerPermissions::default(),
                prov_id,
                RouteSelection::Explicit(ble_rid),
                JobSpec::ReadIdent,
            )
            .unwrap();
        let _ = coord.step_turn(t_now, None, &mut auth).effects.into_vec(); // starts j_active Connecting on ble_rid

        // Now rediscover ble-explicit with canon_id's hardware key at t_now + 100.
        let merged = coord
            .ingest_discovery_at(
                t_now + 100,
                DiscoveryObservation {
                    route_kind: ble_route("ble-explicit"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(hw),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        assert_eq!(merged, canon_id);

        // Bug C check: j_active must be Completed(Disconnected), NOT prematurely Expired!
        assert_eq!(
            coord.lookup_result(t_now + 100, &caller, j_active),
            ResultLookup::Completed(TerminalOutcome::Disconnected {
                outcome_uncertain: false,
                chosen_route: Some(RouteId(1)),
                attempted_routes: Vec::new()
            })
        );

        // Bug D check: j_queued_ble must connect over BLE (ble_rid), NOT LAN!
        let eff = coord
            .step_turn(t_now + 200, None, &mut auth)
            .effects
            .into_vec();
        let connected_route = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    route_kind,
                    ..
                } if *device_id == canon_id => Some((*route_id, route_kind.clone())),
                _ => None,
            })
            .expect("migrated explicit BLE job should issue Connect on canonical device");
        assert_eq!(connected_route.0, ble_rid);
        assert!(
            connected_route.1.is_ble(),
            "migrated explicit BLE job must NOT silently switch to LAN: {:?}",
            connected_route.1
        );
        assert_eq!(
            coord.lookup_result(t_now + 200, &caller, j_queued_ble),
            ResultLookup::Pending
        );
    }

    // -------------------------------------------------------------------------
    // Bug E: DirectUploadDriver receives early [0xFF, 0xFF] (CompressionRefused)
    // plus a trailing notification BEFORE WriteCompleted of compressed START;
    // draining stops at CompressionRefused so bare START is sent first and the
    // trailing notification is preserved until bare START's WriteCompleted.
    // -------------------------------------------------------------------------
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let hw = HardwareKey::MacAddress([0x71, 0x72, 0x73, 0x74, 0x75, 0x76]);
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: ble_route("ble-direct-early"),
                    route_caps: RouteCapabilities::default(),
                    display_name: Some("DirectEarly".into()),
                    hardware_key: Some(hw),
                    target_hint: Some(FirmwareTarget::Esp32),
                    panel_hint: Some((8, 8)),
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
        let j = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xAA; 8], false)),
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, gen) = eff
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
        let h = ConnectionHandle(950);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h,
                    generation: gen,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_comp_start = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } => {
                    assert!(frame.len() > 2, "expected compressed START frame");
                    Some(*write_id)
                }
                _ => None,
            })
            .unwrap();

        // Buffer BOTH [0xFF, 0xFF] refusal AND a trailing bare-START ACK before WriteCompleted!
        coord
            .step_turn(
                2,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h,
                    generation: gen,
                    frame: vec![0xFF, 0xFF],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        coord
            .step_turn(
                3,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h,
                    generation: gen,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();

        // WriteCompleted for compressed START must process [0xFF, 0xFF], STOP draining,
        // and immediately transmit bare uncompressed START ([0x00, 0x70]).
        let eff = coord
            .step_turn(
                4,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h,
                    generation: gen,
                    write_id: w_comp_start,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_bare_start = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } => {
                    assert_eq!(frame, &vec![0x00, wire::CMD_DIRECT_WRITE_START as u8]);
                    Some(*write_id)
                }
                _ => None,
            })
            .expect("must transmit bare uncompressed START after refusal");

        // WriteCompleted for bare START must NOT drain the stale ACK buffered during the
        // refused compressed-START epoch (A3 causality).
        let eff = coord
            .step_turn(
                5,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h,
                    generation: gen,
                    write_id: w_bare_start,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let saw_data = eff.iter().any(|e| {
            matches!(
                e,
                CoordinatorEffect::Transmit { frame, .. }
                    if frame.starts_with(&[0x00, wire::CMD_DIRECT_WRITE_DATA as u8])
            )
        });
        assert!(
            !saw_data,
            "stale notification from compressed-START epoch must NOT authorize DATA after bare START: {eff:?}"
        );
        // Now a fresh ACK for bare START authorizes DATA!
        let eff = coord
            .step_turn(
                6,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h,
                    generation: gen,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            eff.iter().any(|e| matches!(
                e,
                CoordinatorEffect::Transmit { frame, .. }
                    if frame.starts_with(&[0x00, wire::CMD_DIRECT_WRITE_DATA as u8])
            )),
            "fresh bare-START ACK must trigger DATA transmit: {eff:?}"
        );
        assert_eq!(coord.lookup_result(6, &caller, j), ResultLookup::Pending);
    }
}

#[test]
fn pass2_regressions_alias_reconcile_sync_queue_advance_registry_bijection_and_reconnect_guard() {
    use od_host::coordinator::identity::IdentityRegistry;
    use od_host::coordinator::types::DeviceId;

    // 1. IdentityRegistry::default() starts IDs at 1 and bind_hardware maintains a 1:1 bijection.
    let mut reg = IdentityRegistry::default();
    let d1 = reg.alloc_device_id().unwrap();
    let d2 = reg.alloc_device_id().unwrap();
    let r1 = reg.alloc_route_id().unwrap();
    assert_eq!(d1, DeviceId(1));
    assert_eq!(d2, DeviceId(2));
    assert_eq!(r1, RouteId(1));

    let hw_a = HardwareKey::Serial("BIJ-A".into());
    let hw_b = HardwareKey::Serial("BIJ-B".into());
    reg.bind_hardware(hw_a.clone(), d1);
    assert_eq!(reg.lookup_by_hardware(&hw_a), Some(d1));
    assert_eq!(reg.hardware_for_device(d1), Some(&hw_a));
    // Rebinding hw_a to d2 must evict d1's reverse entry.
    reg.bind_hardware(hw_a.clone(), d2);
    assert_eq!(reg.lookup_by_hardware(&hw_a), Some(d2));
    assert_eq!(reg.hardware_for_device(d1), None);
    assert_eq!(reg.hardware_for_device(d2), Some(&hw_a));
    // Rebinding d2 to hw_b must evict hw_a's forward entry.
    reg.bind_hardware(hw_b.clone(), d2);
    assert_eq!(reg.lookup_by_hardware(&hw_a), None);
    assert_eq!(reg.lookup_by_hardware(&hw_b), Some(d2));
    assert_eq!(reg.hardware_for_device(d2), Some(&hw_b));

    // 2. Alias merge with persisted provisional RecoveryRecord propagates needs_reconciliation
    //    and partial_state into the canonical device in memory (not only in storage).
    let mut storage = MemoryStorage::default();
    let mut prov_ps = od_proto::drive_modes::PartialState::default();
    prov_ps.record_full_refresh(Some(0xCAFE_BABE));
    // DeviceId(1) will be `canon`, DeviceId(2) will be `prov`.
    let prov_key = od_host::coordinator::ports::StorageKey::Provisional(DeviceId(2));
    storage.save_partial_state(&prov_key, prov_ps);
    storage.save_recovery_record(od_host::coordinator::ports::RecoveryRecord {
        job_id: JobId(99),
        key: prov_key,
        step_index: 0,
        obligation: od_host::coordinator::ports::RecoveryObligation::ValidateConfiguration,
        reason: "prior-crash".into(),
        recorded_at_ms: 1,
    });
    let mut coord = Coordinator::new(CoordinatorConfig::default(), storage);
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("c");

    let hw_merge = HardwareKey::MacAddress([0xAA, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let canon = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.99.0.1"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("Canon".into()),
            hardware_key: Some(hw_merge.clone()),
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((8, 8)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let prov = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("prov-ble-merge"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("Prov".into()),
            hardware_key: None,
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((8, 8)),
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    assert_eq!(prov, DeviceId(2));
    assert_ne!(canon, prov);
    // Merge prov's BLE route into canon by revealing hw_merge!
    let merged = coord
        .ingest_discovery_at(
            8,
            DiscoveryObservation {
                route_kind: ble_route("prov-ble-merge"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(hw_merge),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    assert_eq!(merged, canon);
    let snap = coord.snapshot();
    let canon_snap = snap.devices.iter().find(|d| d.device_id == canon).unwrap();
    assert!(
        canon_snap.needs_reconciliation,
        "migrating provisional RecoveryRecord into canonical device must set needs_reconciliation in memory"
    );
    assert_eq!(
        canon_snap.partial_state, prov_ps,
        "migrating provisional RecoveryRecord into canonical device must sync partial_state in memory"
    );
    assert_eq!(
        coord.submit_job(
            9,
            caller.clone(),
            CallerPermissions::default(),
            canon,
            RouteSelection::Automatic,
            JobSpec::UploadImage(upload_spec(vec![0x66; 16], false)),
        ),
        Err(RejectReason::NeedsReconciliation)
    );

    // 3a. on_connect_failed finishing a job must immediately advance queued jobs in the same event.
    let mut coord2 = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let hw_adv = HardwareKey::Serial("ADV-QUEUE".into());
    let dev_adv = coord2
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.99.0.2"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw_adv.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    coord2
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("adv-ble"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw_adv.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let lan_rid = coord2.snapshot().devices[0]
        .routes
        .iter()
        .find(|r| matches!(r.kind, RouteKind::Lan { .. }))
        .unwrap()
        .route_id;
    let j0 = coord2
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev_adv,
            RouteSelection::Explicit(lan_rid),
            JobSpec::ReadConfig,
        )
        .unwrap();
    let j1_doomed = coord2
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev_adv,
            RouteSelection::Explicit(lan_rid),
            JobSpec::ReadConfig,
        )
        .unwrap();
    let j2_ok = coord2
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev_adv,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let eff = coord2.step_turn(0, None, &mut auth).effects.into_vec();
    let (_, g0) = find_connect(&eff);
    // Downgrade LAN route below MIN_VIABLE_ROUTE_PAYLOAD (4) while j0 is connecting.
    coord2
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.99.0.2"),
            route_caps: RouteCapabilities {
                max_payload: 2,
                ..RouteCapabilities::default()
            },
            display_name: None,
            hardware_key: Some(hw_adv),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    // Fail j0's connect -> j1_doomed is rejected at dequeue (RouteUnavailable),
    // and j2_ok MUST immediately connect over BLE in the same event turn!
    let eff = coord2
        .step_turn(
            1,
            Some(CoordinatorEvent::ConnectFailed {
                device_id: dev_adv,
                route_id: lan_rid,
                generation: g0,
                kind: od_host::coordinator::types::ConnectFailureKind::Transport,
                reason: "down".into(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert!(matches!(
        coord2.lookup_result(1, &caller, j0),
        ResultLookup::Completed(TerminalOutcome::Failed { .. })
    ));
    assert_eq!(
        coord2.lookup_result(1, &caller, j1_doomed),
        ResultLookup::Completed(TerminalOutcome::Rejected(RejectReason::RouteUnavailable))
    );
    assert_eq!(
        coord2.lookup_result(1, &caller, j2_ok),
        ResultLookup::Pending
    );
    assert!(
        eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Connect {
                device_id,
                route_kind: RouteKind::Ble { .. },
                ..
            } if *device_id == dev_adv
        )),
        "queued successor j2_ok must immediately connect after ConnectFailed, got {eff:?}"
    );

    // 3b. ensure_eligible_connection failing an ALREADY-ACTIVE job during poll() must immediately
    //     advance the next queued successor in the same poll() without stranding it.
    let mut coord2b = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let hw_adv2 = HardwareKey::Serial("ADV-ACTIVE".into());
    let dev_adv2 = coord2b
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.99.0.20"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw_adv2.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    coord2b
        .ingest_discovery(DiscoveryObservation {
            route_kind: ble_route("adv2-ble"),
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(hw_adv2.clone()),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let lan_rid2 = coord2b.snapshot().devices[0]
        .routes
        .iter()
        .find(|r| matches!(r.kind, RouteKind::Lan { .. }))
        .unwrap()
        .route_id;
    let j_active = coord2b
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev_adv2,
            RouteSelection::Explicit(lan_rid2),
            JobSpec::Compound {
                steps: vec![CompoundStep::AwaitNextStep, CompoundStep::ReadConfig],
            },
        )
        .unwrap();
    let j_succ = coord2b
        .submit_job(
            0,
            caller.clone(),
            CallerPermissions::default(),
            dev_adv2,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .unwrap();
    let eff = coord2b.step_turn(0, None, &mut auth).effects.into_vec();
    let (_, ga) = find_connect(&eff);
    let ha = ConnectionHandle(915);
    // Connect on LAN -> j_active pauses at AwaitNextStep.
    coord2b
        .step_turn(
            1,
            Some(CoordinatorEvent::Connected {
                device_id: dev_adv2,
                route_id: lan_rid2,
                handle: ha,
                generation: ga,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    // Disconnect link while paused at AwaitNextStep? No — Disconnected fails active job.
    // Instead, resume while still Connected after downgrading LAN, wait: Connected link teardown
    // starts CleaningUp; once Disconnected arrives, ensure_eligible_connection runs on active j_active
    // in Ready with Disconnected link and fails j_active with FailureReason::RouteUnavailable!
    coord2b
        .ingest_discovery(DiscoveryObservation {
            route_kind: lan_route("10.99.0.20"),
            route_caps: RouteCapabilities {
                max_payload: 2,
                ..RouteCapabilities::default()
            },
            display_name: None,
            hardware_key: Some(hw_adv2),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    coord2b
        .resume_compound_step(2, &caller, j_active, None)
        .unwrap();
    // Poll tears down the now-non-viable LAN link (TearingDownPriorLink).
    let eff = coord2b.step_turn(2, None, &mut auth).effects.into_vec();
    assert!(eff
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })));
    // Disconnected completes cleanup and advances active j_active -> ensure_eligible_connection
    // sees Disconnected + no eligible route -> fails j_active with FailureReason::RouteUnavailable
    // (StageOutcome::JobFinished) -> MUST immediately dequeue and connect j_succ on BLE!
    let eff = coord2b
        .step_turn(
            3,
            Some(CoordinatorEvent::Disconnected {
                device_id: dev_adv2,
                handle: ha,
                generation: ga,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert_eq!(
        coord2b.lookup_result(3, &caller, j_active),
        ResultLookup::Completed(TerminalOutcome::Failed {
            reason: FailureReason::RouteUnavailable,
            outcome_uncertain: false,
            chosen_route: Some(RouteId(1)),
            attempted_routes: Vec::new()
        })
    );
    assert_eq!(
        coord2b.lookup_result(3, &caller, j_succ),
        ResultLookup::Pending
    );
    assert!(
        eff.iter().any(|e| matches!(
            e,
            CoordinatorEffect::Connect {
                device_id,
                route_kind: RouteKind::Ble { .. },
                ..
            } if *device_id == dev_adv2
        )),
        "queued successor j_succ must not be stranded after ensure_eligible_connection finishes j_active, got {eff:?}"
    );

    // 4. PlannedReconnect with a permission-disallowed new_route (both LAN->BLE and BLE->LAN)
    //    must initiate teardown, fail PermissionDenied, and never register a phantom route.
    let cases = [
        (
            "RECONN-GUARD-BLE",
            lan_route("10.99.0.3"),
            ble_route("phantom-ble"),
            CallerPermissions {
                allow_ble: false,
                ..CallerPermissions::default()
            },
        ),
        (
            "RECONN-GUARD-LAN",
            ble_route("init-ble"),
            lan_route("10.99.0.4"),
            CallerPermissions {
                allow_lan: false,
                ..CallerPermissions::default()
            },
        ),
    ];
    for (idx, (serial, initial_route, forbidden_route, perms)) in cases.into_iter().enumerate() {
        let mut coord3 = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let dev_rc = coord3
            .ingest_discovery(DiscoveryObservation {
                route_kind: initial_route,
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial(serial.into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        let j_rc = coord3
            .submit_job(
                0,
                caller.clone(),
                perms,
                dev_rc,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::PlannedReconnect {
                        new_route: Some(forbidden_route.clone()),
                        verify_identity: true,
                    }],
                },
            )
            .unwrap();
        let eff = coord3.step_turn(0, None, &mut auth).effects.into_vec();
        let (r_rc, g_rc) = find_connect(&eff);
        let h_rc = ConnectionHandle(920 + idx as u64);
        let eff = coord3
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev_rc,
                    route_id: r_rc,
                    handle: h_rc,
                    generation: g_rc,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            eff.iter().any(
                |e| matches!(e, CoordinatorEffect::Disconnect { handle, .. } if *handle == h_rc)
            ),
            "failing PlannedReconnect on live link must initiate teardown, got {eff:?}"
        );
        let eff = coord3
            .step_turn(
                2,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev_rc,
                    handle: h_rc,
                    generation: g_rc,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            eff.iter().any(|e| matches!(
                    e,
                    CoordinatorEffect::JobTerminal {
                        job_id,
                        outcome: TerminalOutcome::Failed {
                            reason: FailureReason::PermissionDenied(_),
                            outcome_uncertain: false,
            ..
                        },
                    } if *job_id == j_rc
                )),
            "expected Failed(PermissionDenied) for disallowed PlannedReconnect, got {eff:?}"
        );
        let snap3 = coord3.snapshot();
        assert!(
            !snap3.devices[0]
                .routes
                .iter()
                .any(|r| r.kind == forbidden_route),
            "disallowed PlannedReconnect route must not be registered on device"
        );
    }
}

#[test]
fn round2_audit_regressions_pipe_mtu_clamp_hw_reassignment_trailing_reconnect_auth_and_coarse_timeout(
) {
    let mut auth = FakeAuthenticator::default();
    let caller = CallerId::new("r2");

    // 1. Mid-MTU route (PIPE_MAX_FRAME < max_payload < DIRECT_PREFERRED_MIN_PAYLOAD) still selects
    //    Pipe and clamps client_max_frame to PIPE_MAX_FRAME (244) for compatibility.
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let dev = coord
            .ingest_discovery(DiscoveryObservation {
                route_kind: lan_route("10.100.0.1"),
                route_caps: RouteCapabilities {
                    max_payload: 512,
                    ..RouteCapabilities::default()
                },
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("LAN-MTU".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        let job = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xAB; 64], false)),
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, gen) = find_connect(&eff);
        let ch = ConnectionHandle(1001);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: ch,
                    generation: gen,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let start_frame = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { frame, .. }
                    if frame.get(1) == Some(&(wire::CMD_PIPE_WRITE_START as u8)) =>
                {
                    Some(frame.clone())
                }
                _ => None,
            })
            .expect("Pipe START must succeed on mid-MTU route above PIPE_MAX_FRAME");
        let client_max_frame = u16::from_le_bytes([start_frame[6], start_frame[7]]);
        assert_eq!(client_max_frame, wire::PIPE_MAX_FRAME as u16);
        assert_eq!(coord.lookup_result(1, &caller, job), ResultLookup::Pending);
    }

    // 1b. High-MTU LAN route (max_payload = OD_LAN_MAX_PAYLOAD >= DIRECT_PREFERRED_MIN_PAYLOAD)
    //     selects Direct Write for multi-KB chunks instead of 240-byte Pipe frames.
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let dev = coord
            .ingest_discovery(DiscoveryObservation {
                route_kind: lan_route("10.100.0.2"),
                route_caps: RouteCapabilities {
                    max_payload: wire::OD_LAN_MAX_PAYLOAD as usize,
                    ..RouteCapabilities::default()
                },
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("LAN-DIRECT".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        let job = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xAB; 64], false)),
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, gen) = find_connect(&eff);
        let ch = ConnectionHandle(1002);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: ch,
                    generation: gen,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let has_direct_start = eff.iter().any(|e| {
            matches!(
                e,
                CoordinatorEffect::Transmit { frame, .. }
                    if frame.get(0..2)
                        == Some(&(wire::CMD_DIRECT_WRITE_START as u16).to_be_bytes()[..])
            )
        });
        assert!(
            has_direct_start,
            "High-MTU LAN route must select Direct Write START instead of 240 B Pipe"
        );
        assert_eq!(coord.lookup_result(1, &caller, job), ResultLookup::Pending);
    }

    // 2. Reassigning a LAN IP from hardware-bound HW_B to HW_A must NOT hijack HW_B's queued jobs
    //    onto HW_A and must NOT brick HW_B when HW_B reappears on a new IP.
    {
        let mut storage = MemoryStorage::default();
        let hw_a = HardwareKey::Serial("HW-A".into());
        let hw_b = HardwareKey::Serial("HW-B".into());
        let mut ps_b = od_proto::drive_modes::PartialState::default();
        ps_b.record_full_refresh(Some(0xBEEF_1234));
        storage.save_partial_state(
            &od_host::coordinator::ports::StorageKey::Hardware(hw_b.clone()),
            ps_b,
        );

        let mut coord = Coordinator::new(CoordinatorConfig::default(), storage);
        let dev_a = coord
            .ingest_discovery(DiscoveryObservation {
                route_kind: lan_route("10.100.0.10"),
                route_caps: RouteCapabilities::default(),
                display_name: Some("A".into()),
                hardware_key: Some(hw_a.clone()),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        let dev_b = coord
            .ingest_discovery(DiscoveryObservation {
                route_kind: lan_route("10.100.0.20"),
                route_caps: RouteCapabilities::default(),
                display_name: Some("B".into()),
                hardware_key: Some(hw_b.clone()),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        let j_b = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev_b,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    new_etag: Some(0x1234_5678),
                    ..upload_spec(vec![0x77; 16], false)
                }),
            )
            .unwrap();

        // DHCP reassigns 10.100.0.20 to HW_A.
        let resolved = coord
            .ingest_discovery_at(
                5,
                DiscoveryObservation {
                    route_kind: lan_route("10.100.0.20"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(hw_a),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        assert_eq!(resolved, dev_a);
        // HW_B's mutating job must be rejected (RouteUnavailable), NEVER hijacked onto HW_A!
        assert_eq!(
            coord.lookup_result(5, &caller, j_b),
            ResultLookup::Completed(TerminalOutcome::Rejected(RejectReason::RouteUnavailable))
        );
        let snap = coord.snapshot();
        let snap_a = snap.devices.iter().find(|d| d.device_id == dev_a).unwrap();
        assert_eq!(snap_a.queued_jobs, 0);
        assert!(snap_a.active_job.is_none());

        // HW_B reappears on a new IP -> must be cleanly re-registered with its durable partial_state intact!
        let dev_b_new = coord
            .ingest_discovery_at(
                10,
                DiscoveryObservation {
                    route_kind: lan_route("10.100.0.21"),
                    route_caps: RouteCapabilities::default(),
                    display_name: Some("B".into()),
                    hardware_key: Some(hw_b),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let snap2 = coord.snapshot();
        let snap_b = snap2
            .devices
            .iter()
            .find(|d| d.device_id == dev_b_new)
            .expect("HW_B must be cleanly re-registered on new IP");
        assert_eq!(snap_b.partial_state, ps_b);
    }

    // 3. Trailing PlannedReconnect with require_auth: true completes on Connected without spurious StartAuth.
    {
        let mut auth_def = FakeAuthenticator::deferred();
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let dev = coord
            .ingest_discovery(DiscoveryObservation {
                route_kind: lan_route("10.100.0.30"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("TRAIL-RECONN".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        let j = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions {
                    require_auth: true,
                    ..CallerPermissions::default()
                },
                dev,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::PlannedReconnect {
                        new_route: None,
                        verify_identity: false,
                    }],
                },
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth_def).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(1030);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth_def,
            )
            .effects
            .into_vec();
        let req_id = eff
            .iter()
            .find_map(|e| match *e {
                CoordinatorEffect::StartAuth { request_id, .. } => Some(request_id),
                _ => None,
            })
            .expect("initial step requires auth");
        let eff = coord
            .step_turn(
                2,
                Some(CoordinatorEvent::AuthCompleted {
                    device_id: dev,
                    generation: g1,
                    request_id: req_id,
                    outcome: od_host::coordinator::ports::AuthOutcome::Authenticated {
                        expires_at: None,
                        session_tag: 1,
                    },
                }),
                &mut auth_def,
            )
            .effects
            .into_vec();
        assert!(eff
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Disconnect { handle, .. } if *handle == h1)));
        let eff = coord
            .step_turn(
                3,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth_def,
            )
            .effects
            .into_vec();
        let (_, g2) = find_connect(&eff);
        let h2 = ConnectionHandle(1031);
        let eff = coord
            .step_turn(
                4,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h2,
                    generation: g2,
                }),
                &mut auth_def,
            )
            .effects
            .into_vec();
        assert!(
            !eff.iter()
                .any(|e| matches!(e, CoordinatorEffect::StartAuth { .. })),
            "trailing PlannedReconnect completion must not trigger spurious StartAuth, got {eff:?}"
        );
        assert!(matches!(
            coord.lookup_result(4, &caller, j),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
    }

    // 4. NativeJobHandle::cancel on a terminal-but-unpolled handle returns AlreadyTerminal (not NotFound).
    {
        let drv = NativeCoordinatorDriver::new(
            CoordinatorConfig::default(),
            MemoryStorage::default(),
            FakeAuthenticator::default(),
        );
        let dev = drv.with_coordinator(|c| {
            c.ingest_discovery(DiscoveryObservation {
                route_kind: lan_route("10.100.0.40"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("CANCEL-TERM".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap()
        });
        let h = drv
            .submit(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        // First cancel finishes the queued job immediately, recording TerminalOutcome in slot.
        assert_eq!(h.cancel(1), Ok(()));
        // Second cancel BEFORE polling `h` must return AlreadyTerminal, not NotFound.
        assert_eq!(h.cancel(2), Err(CancelError::AlreadyTerminal));
    }

    // 5. Coarse clock jump past both PipeAckRetry and UploadInactivity expires with UploadInactivity
    //    timeout rather than Protocol("... Session(InvalidTiming)").
    {
        let mut coord = Coordinator::new(
            CoordinatorConfig {
                pipe_ack_retry_timeout_ms: 500,
                upload_inactivity_timeout_ms: 2_000,
                ..CoordinatorConfig::default()
            },
            MemoryStorage::default(),
        );
        let dev = coord
            .ingest_discovery(DiscoveryObservation {
                route_kind: lan_route("10.100.0.50"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("COARSE-JUMP".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        let job = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0x5A; 64], false)),
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, gen) = find_connect(&eff);
        let ch = ConnectionHandle(1050);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: ch,
                    generation: gen,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_start = eff
            .iter()
            .find_map(|e| match *e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(write_id),
                _ => None,
            })
            .unwrap();
        coord
            .step_turn(
                2,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: ch,
                    generation: gen,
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
                    handle: ch,
                    generation: gen,
                    frame: pipe_start_ack_le(32),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        for e in eff {
            if let CoordinatorEffect::Transmit { write_id, .. } = e {
                coord
                    .step_turn(
                        4,
                        Some(CoordinatorEvent::WriteCompleted {
                            device_id: dev,
                            handle: ch,
                            generation: gen,
                            write_id,
                        }),
                        &mut auth,
                    )
                    .effects
                    .into_vec();
            }
        }
        // Next deadline is PipeAckRetry at 504; inactivity deadline is 2003.
        // Jump straight to 5000 (past both!) and verify UploadInactivity timeout wins cleanly.
        let exp = coord.poll_timers(5_000);
        assert!(exp
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })));
        coord
            .step_turn(
                5_001,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: ch,
                    generation: gen,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert_eq!(
            coord.lookup_result(5_001, &caller, job),
            ResultLookup::Completed(TerminalOutcome::TimedOut {
                phase: TimeoutPhase::UploadInactivity,
                outcome_uncertain: false,
                chosen_route: Some(RouteId(1)),
                attempted_routes: Vec::new()
            })
        );
    }
}

#[test]
fn r6_r7_r8_r9_combined_coverage_and_edge_cases() {
    // R8: active_step_results caller isolation while paused at AwaitNextStep with ConfigRead bytes.
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let mut auth = FakeAuthenticator::always_succeed(None);
    let owner = CallerId::new("r8-owner");
    let intruder = CallerId::new("r8-intruder");
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: lan_route("10.10.8.1"),
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("HW-R8".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    let job = coord
        .submit_job(
            0,
            owner.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::Compound {
                steps: vec![CompoundStep::ReadConfig, CompoundStep::AwaitNextStep],
            },
        )
        .unwrap();
    let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
    let (rid, g1) = find_connect(&eff);
    let h1 = ConnectionHandle(8001);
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
    let w_cfg = eff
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
                write_id: w_cfg,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            3,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: valid_flex_config_chunk(),
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    assert_eq!(
        coord.active_step_results(&intruder, job),
        Err(od_host::coordinator::types::AccessError::Unauthorized)
    );
    assert!(matches!(
        coord.active_step_results(&owner, job),
        Ok([StepResult::ConfigRead {
            capabilities: Some(_),
            ..
        }])
    ));

    // R6: non-empty FlexTLV config without DisplayConfig clears stale drive_capabilities & supports_partial.
    let mut empty_flex = [0u8; 32];
    let b = od_proto::config::FlexBuilder::new(&mut empty_flex).unwrap();
    let empty_bytes = b.finish().unwrap();
    let mut chunk_empty = vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0];
    chunk_empty.extend_from_slice(&(empty_bytes.len() as u16).to_le_bytes());
    chunk_empty.extend_from_slice(empty_bytes);

    coord
        .resume_compound_step(4, &owner, job, Some(CompoundStep::ReadConfig))
        .unwrap();
    let eff = coord.step_turn(4, None, &mut auth).effects.into_vec();
    let w_cfg2 = eff
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
            _ => None,
        })
        .unwrap();
    let _ = coord
        .step_turn(
            5,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: h1,
                generation: g1,
                write_id: w_cfg2,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let _ = coord
        .step_turn(
            6,
            Some(CoordinatorEvent::Notification {
                device_id: dev,
                handle: h1,
                generation: g1,
                frame: chunk_empty,
            }),
            &mut auth,
        )
        .effects
        .into_vec();
    let snap = coord.snapshot();
    assert!(
        snap.devices[0].drive_capabilities.is_none(),
        "non-empty config without capabilities must clear stale drive_capabilities"
    );
    assert!(!snap.devices[0].transfer_capabilities.supports_partial);
    assert!(!snap.devices[0].transfer_capabilities.is_1bpp);

    // Establish that stale capabilities from the earlier valid config CANNOT authorize the next partial upload:
    // zero outbound Transmit frames are emitted and the job fails closed with FailureReason::Protocol.
    let j_stale_partial = coord
        .submit_job(
            7,
            owner.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::UploadImage(UploadImageSpec {
                frame_bytes: vec![0x99; 8],
                width: 296,
                height: 128,
                want_partial: true,
                partial_rect: Some(od_proto::drive_modes::PartialRect {
                    x: 0,
                    y: 0,
                    w: 8,
                    h: 8,
                }),
                new_etag: Some(0x7777),
                refresh_mode: UploadRefreshMode::Partial,
                prefer_compression: false,
                require_auth: false,
                security: DirectSecurity::Plaintext,
                drive_mode: None,
            }),
        )
        .unwrap();
    let stale_eff = coord.step_turn(7, None, &mut auth).effects.into_vec();
    assert!(
        !stale_eff
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Transmit { .. })),
        "stale capabilities must not authorize any partial upload transmit: {stale_eff:?}"
    );
    let _ = coord
        .step_turn(
            8,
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
        coord.lookup_result(8, &owner, j_stale_partial),
        ResultLookup::Completed(TerminalOutcome::Failed {
            reason: FailureReason::Protocol(_),
            ..
        })
    ));

    // R6 (A2 closeout): uncertain baseline -> confirmed full replacement -> storage reload -> valid partial upload.
    {
        let mut c1 = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth1 = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("r6-reload");
        let obs = DiscoveryObservation {
            route_kind: lan_route("10.16.0.1"),
            route_caps: RouteCapabilities::default(),
            display_name: Some("TagR6".into()),
            hardware_key: Some(HardwareKey::Serial("HW-R6-RELOAD".into())),
            target_hint: Some(FirmwareTarget::Esp32),
            panel_hint: Some((296, 128)),
            payload: DiscoveryPayload::None,
        };
        let d1 = c1.ingest_discovery_at(0, obs.clone()).unwrap();
        let caps = TransferCapabilities {
            supports_pipe: false,
            supports_compression: false,
            supports_partial: true,
            is_1bpp: true,
        };
        c1.set_transfer_capabilities(d1, caps);

        // Helper closure to drive one Direct upload through START -> DATA -> END -> optional disconnect/complete.
        let drive_direct = |c: &mut Coordinator<MemoryStorage>,
                            a: &mut FakeAuthenticator,
                            t_base: u64,
                            d: od_host::coordinator::types::DeviceId,
                            h: ConnectionHandle,
                            g: ConnectionGeneration,
                            mut eff: Vec<CoordinatorEffect>,
                            start_cmd: u8,
                            drop_after_end: bool| {
            let mut t = t_base;
            let w_start = eff
                .iter()
                .find_map(|e| match e {
                    CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                    _ => None,
                })
                .unwrap();
            let _ = c
                .step_turn(
                    t,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: d,
                        handle: h,
                        generation: g,
                        write_id: w_start,
                    }),
                    a,
                )
                .effects
                .into_vec();
            t += 1;
            eff = c
                .step_turn(
                    t,
                    Some(CoordinatorEvent::Notification {
                        device_id: d,
                        handle: h,
                        generation: g,
                        frame: vec![wire::RESP_ACK as u8, start_cmd],
                    }),
                    a,
                )
                .effects
                .into_vec();
            let w_data = eff
                .iter()
                .find_map(|e| match e {
                    CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                    _ => None,
                })
                .unwrap();
            t += 1;
            let _ = c
                .step_turn(
                    t,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: d,
                        handle: h,
                        generation: g,
                        write_id: w_data,
                    }),
                    a,
                )
                .effects
                .into_vec();
            t += 1;
            eff = c
                .step_turn(
                    t,
                    Some(CoordinatorEvent::Notification {
                        device_id: d,
                        handle: h,
                        generation: g,
                        frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
                    }),
                    a,
                )
                .effects
                .into_vec();
            let w_end = eff
                .iter()
                .find_map(|e| match e {
                    CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                    _ => None,
                })
                .unwrap();
            t += 1;
            let _ = c
                .step_turn(
                    t,
                    Some(CoordinatorEvent::WriteCompleted {
                        device_id: d,
                        handle: h,
                        generation: g,
                        write_id: w_end,
                    }),
                    a,
                )
                .effects
                .into_vec();
            t += 1;
            if drop_after_end {
                let _ = c
                    .step_turn(
                        t,
                        Some(CoordinatorEvent::Disconnected {
                            device_id: d,
                            handle: h,
                            generation: g,
                        }),
                        a,
                    )
                    .effects
                    .into_vec();
            } else {
                let _ = c
                    .step_turn(
                        t,
                        Some(CoordinatorEvent::Notification {
                            device_id: d,
                            handle: h,
                            generation: g,
                            frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8],
                        }),
                        a,
                    )
                    .effects
                    .into_vec();
                t += 1;
                let _ = c
                    .step_turn(
                        t,
                        Some(CoordinatorEvent::Notification {
                            device_id: d,
                            handle: h,
                            generation: g,
                            frame: vec![
                                wire::RESP_ACK as u8,
                                wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                            ],
                        }),
                        a,
                    )
                    .effects
                    .into_vec();
            }
            t
        };

        // 1. Trigger uncertain Direct commit -> needs_display_baseline = true.
        let j_unc = c1
            .submit_job(
                1,
                caller.clone(),
                CallerPermissions::default(),
                d1,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    frame_bytes: vec![0x11; 8],
                    width: 296,
                    height: 128,
                    want_partial: false,
                    partial_rect: None,
                    new_etag: Some(0x1001),
                    refresh_mode: UploadRefreshMode::Full,
                    prefer_compression: false,
                    require_auth: false,
                    security: DirectSecurity::Plaintext,
                    drive_mode: None,
                }),
            )
            .unwrap();
        let eff = c1.step_turn(1, None, &mut auth1).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(8601);
        let eff = c1
            .step_turn(
                2,
                Some(CoordinatorEvent::Connected {
                    device_id: d1,
                    route_id: rid,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth1,
            )
            .effects
            .into_vec();
        let t = drive_direct(
            &mut c1,
            &mut auth1,
            3,
            d1,
            h1,
            g1,
            eff,
            wire::CMD_DIRECT_WRITE_START as u8,
            true,
        );
        assert!(matches!(
            c1.lookup_result(t, &caller, j_unc),
            ResultLookup::Completed(TerminalOutcome::UnknownDeviceOutcome { .. })
        ));
        assert!(c1.snapshot().devices[0].needs_reconciliation);
        assert!(c1.snapshot().devices[0].needs_display_baseline);

        // Reconcile config first to clear ValidateConfiguration while ConfirmDisplayBaseline remains.
        let j_rec = c1
            .submit_job(
                t + 1,
                caller.clone(),
                CallerPermissions::default(),
                d1,
                RouteSelection::Automatic,
                JobSpec::ReconcileState,
            )
            .unwrap();
        let eff = c1.step_turn(t + 1, None, &mut auth1).effects.into_vec();
        let (rid_r, g_r) = find_connect(&eff);
        let h_r = ConnectionHandle(8600);
        let eff = c1
            .step_turn(
                t + 2,
                Some(CoordinatorEvent::Connected {
                    device_id: d1,
                    route_id: rid_r,
                    handle: h_r,
                    generation: g_r,
                }),
                &mut auth1,
            )
            .effects
            .into_vec();
        let w_rec = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = c1
            .step_turn(
                t + 3,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: d1,
                    handle: h_r,
                    generation: g_r,
                    write_id: w_rec,
                }),
                &mut auth1,
            )
            .effects
            .into_vec();
        let _ = c1
            .step_turn(
                t + 4,
                Some(CoordinatorEvent::Notification {
                    device_id: d1,
                    handle: h_r,
                    generation: g_r,
                    frame: valid_flex_config_chunk(),
                }),
                &mut auth1,
            )
            .effects
            .into_vec();
        assert!(matches!(
            c1.lookup_result(t + 4, &caller, j_rec),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
        assert!(!c1.snapshot().devices[0].needs_reconciliation);
        assert!(c1.snapshot().devices[0].needs_display_baseline);
        c1.set_transfer_capabilities(d1, caps);
        let t = t + 4;

        // 2. Confirmed full replacement clears needs_display_baseline and persists PartialState.
        let j_full = c1
            .submit_job(
                t + 1,
                caller.clone(),
                CallerPermissions::default(),
                d1,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    frame_bytes: vec![0x33; 8],
                    width: 296,
                    height: 128,
                    want_partial: false,
                    partial_rect: None,
                    new_etag: Some(0xABCD_1234),
                    refresh_mode: UploadRefreshMode::Full,
                    prefer_compression: false,
                    require_auth: false,
                    security: DirectSecurity::Plaintext,
                    drive_mode: None,
                }),
            )
            .unwrap();
        let eff = c1.step_turn(t + 1, None, &mut auth1).effects.into_vec();
        let t2 = drive_direct(
            &mut c1,
            &mut auth1,
            t + 2,
            d1,
            h_r,
            g_r,
            eff,
            wire::CMD_DIRECT_WRITE_START as u8,
            false,
        );
        assert!(matches!(
            c1.lookup_result(t2, &caller, j_full),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
        assert!(!c1.snapshot().devices[0].needs_display_baseline);

        // 3. Reload persisted storage into a fresh Coordinator and run a valid partial upload.
        let persisted = c1.storage().clone();
        let mut c2 = Coordinator::new(CoordinatorConfig::default(), persisted);
        let mut auth2 = FakeAuthenticator::always_succeed(None);
        let d2 = c2.ingest_discovery_at(0, obs).unwrap();
        c2.set_transfer_capabilities(d2, caps);
        assert!(!c2.snapshot().devices[0].needs_display_baseline);
        let j_part = c2
            .submit_job(
                1,
                caller.clone(),
                CallerPermissions::default(),
                d2,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    frame_bytes: vec![0x44; 16],
                    width: 296,
                    height: 128,
                    want_partial: true,
                    partial_rect: Some(od_proto::drive_modes::PartialRect {
                        x: 0,
                        y: 0,
                        w: 8,
                        h: 8,
                    }),
                    new_etag: Some(0xABCD_5678),
                    refresh_mode: UploadRefreshMode::Partial,
                    prefer_compression: false,
                    require_auth: false,
                    security: DirectSecurity::Plaintext,
                    drive_mode: None,
                }),
            )
            .unwrap();
        let eff = c2.step_turn(1, None, &mut auth2).effects.into_vec();
        let (rid3, g3) = find_connect(&eff);
        let h3 = ConnectionHandle(8603);
        let eff = c2
            .step_turn(
                2,
                Some(CoordinatorEvent::Connected {
                    device_id: d2,
                    route_id: rid3,
                    handle: h3,
                    generation: g3,
                }),
                &mut auth2,
            )
            .effects
            .into_vec();
        let t3 = drive_direct(
            &mut c2,
            &mut auth2,
            3,
            d2,
            h3,
            g3,
            eff,
            wire::CMD_PARTIAL_WRITE_START as u8,
            false,
        );
        match c2.lookup_result(t3, &caller, j_part) {
            ResultLookup::Completed(TerminalOutcome::Completed(res)) => {
                assert!(matches!(
                    res.steps.as_slice(),
                    [StepResult::ImageUploaded {
                        is_partial: true,
                        etag: Some(0xABCD_5678),
                        ..
                    }]
                ));
            }
            other => panic!("expected completed partial upload, got {other:?}"),
        }
    }
}

/// Complete coverage matrix for OD-107 §7's seven concrete scenarios:
/// 1. §7.1 Unified two-tag scenario (`ConfigRead` + compressed `UploadImage` on Tag A, queued upload
///    on Tag A, concurrent Tag B job, Tag A cancel + delayed upload replies -> zero false completion
///    on Tag A's queued job while Tag B completes concurrently): `r9_two_simultaneous_tags_and_section7_coverage_matrix` (Part 1).
/// 2. §7.2 Automatic route fallback & `attempted_routes` failure diagnostics (LAN transient fail -> single
///    BLE fallback -> `Completed`; no second fallback + populated `attempted_routes` when BLE also fails;
///    forbidden fallback on `IdentityMismatch` and `PermissionDenied`): `r9_two_simultaneous_tags_and_section7_coverage_matrix` (Part 2).
/// 3. §7.3 Dependent compound steps (`[ReadConfig, AwaitNextStep]` -> `active_step_results` -> async
///    `resume_compound_step` wakeup) & multi-step `[UploadImage, PlannedReconnect(verify_identity: true),
///    UploadImage(require_auth: true)]` with Reboot ETag invalidation, stale pre-reconnect auth clear,
///    fresh post-reconnect auth, and competing queued caller: `r3_async_resume_and_conflict_clear_wake_driver_on_both_adapters`,
///    `ac6_planned_reconnect_ident_verification_mid_upload_auth_expiry_and_coalescing`, and Part 3 below.
/// 4. §7.4 Live-link ordered drain (`BeginOrderedDrain` without `Disconnect` + delayed `START ACK`/`SACK`/
///    `END ACK`/`REFRESH_SUCCESS` + successor reuse on same `(handle, generation)`), retired deadline
///    non-interference, and `u32::MAX` (`4_294_967_295` ms) `od_proto::session::Ms` clock wrap during
///    an active upload: `a4_tokenized_ordered_drain_exclusivity_stale_token_and_timeout_teardown` and Part 4 below.
/// 5. §7.5 Deterministic before/at/after checks for `TimeoutPhase::{Auth, Write, Refresh}` (`Refresh`
///    timeout recording `UnknownDeviceOutcome` + reconciliation barrier) and active-job
///    `Cancelled { cleanup_completed: false, .. }`: Part 5 below.
/// 6. §7.6 Async future `Drop` across all 5 await stages (queued, connecting, authenticating, awaiting ACK,
///    awaiting refresh) with live `SharedFakeClock`, full `cleanup_timeout_ms` budget, zero leaked
///    bytes/timers, and clean successor completion: `b1_b2_b3_bounds_metadata_accounting_trust_boundary_and_injected_clock`,
///    `native_adapter_future_waker_progress_stream_and_drop_clock_sync`, and Part 6 below.
/// 7. §7.7 Exact `N` and `N + 1` capacity boundaries for `max_global_jobs` (`GlobalQueueFull`),
///    `max_retained_bytes_per_device` (`DeviceBytesExceeded`), and `max_global_retained_bytes`
///    (`GlobalBytesExceeded`): Part 7 below.
#[test]
fn r9_two_simultaneous_tags_and_section7_coverage_matrix() {
    use od_host::coordinator::ports::{AuthOutcome, SharedFakeClock};
    use od_host::coordinator::types::{ConnectFailureKind, TimeoutPhase};

    // --- Part 1 (§7.1): Unified two-tag scenario ---
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let c_a = CallerId::new("tag-a-caller");
        let c_b = CallerId::new("tag-b-caller");

        let tag_a = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.19.0.1"),
                    route_caps: RouteCapabilities {
                        supports_ordered_drain: true,
                        ..RouteCapabilities::default()
                    },
                    display_name: Some("TagA".into()),
                    hardware_key: Some(HardwareKey::Serial("TAG-A".into())),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let tag_b = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: ble_route("BB:BB:BB:00:00:02"),
                    route_caps: RouteCapabilities::default(),
                    display_name: Some("TagB".into()),
                    hardware_key: Some(HardwareKey::Serial("TAG-B".into())),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();

        // Tag A active job: [ReadConfig, UploadImage(compressed via ZlibRsEncoder)].
        let ja1 = coord
            .submit_job(
                0,
                c_a.clone(),
                CallerPermissions::default(),
                tag_a,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![
                        CompoundStep::ReadConfig,
                        CompoundStep::UploadImage(upload_spec(vec![0xA1; 32], false)),
                    ],
                },
            )
            .unwrap();
        // Tag A queued upload-expecting job:
        let ja2 = coord
            .submit_job(
                0,
                c_a.clone(),
                CallerPermissions::default(),
                tag_a,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    prefer_compression: false,
                    ..upload_spec(vec![0xA2; 8], false)
                }),
            )
            .unwrap();
        // Tag B concurrent job:
        let jb1 = coord
            .submit_job(
                0,
                c_b.clone(),
                CallerPermissions::default(),
                tag_b,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();

        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (ra, ga) = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    generation,
                    ..
                } if *device_id == tag_a => Some((*route_id, *generation)),
                _ => None,
            })
            .unwrap();
        let (rb, gb) = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    generation,
                    ..
                } if *device_id == tag_b => Some((*route_id, *generation)),
                _ => None,
            })
            .unwrap();
        let ha = ConnectionHandle(9101);
        let hb = ConnectionHandle(9102);

        // Connect both tags concurrently.
        let eff_a = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: tag_a,
                    route_id: ra,
                    handle: ha,
                    generation: ga,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff_b = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: tag_b,
                    route_id: rb,
                    handle: hb,
                    generation: gb,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let wa_cfg = eff_a
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let wb_cfg = eff_b
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();

        // Tag A finishes ReadConfig and automatically starts compressed Pipe UploadImage (ZlibRsEncoder).
        let _ = coord
            .step_turn(
                2,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    write_id: wa_cfg,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff_a_up = coord
            .step_turn(
                3,
                Some(CoordinatorEvent::Notification {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    frame: valid_flex_config_chunk(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let (_, start_frame) = eff_a_up
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit {
                    write_id, frame, ..
                } => Some((*write_id, frame.clone())),
                _ => None,
            })
            .expect("Tag A must emit compressed Pipe START");
        assert_eq!(start_frame[1], wire::CMD_PIPE_WRITE_START as u8);
        assert_ne!(
            start_frame[3] & (wire::PIPE_FLAG_COMPRESSED as u8),
            0,
            "Pipe START must set PIPE_FLAG_COMPRESSED"
        );

        // Cancel Tag A's active upload -> emits BeginOrderedDrain (not Disconnect).
        let cancel_eff = coord.cancel_job(4, &c_a, ja1).unwrap();
        let drain_tok = cancel_eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::BeginOrderedDrain { drain_token, .. } => Some(*drain_token),
                _ => None,
            })
            .expect("Tag A ordered-drain route must emit BeginOrderedDrain");
        assert!(!cancel_eff
            .iter()
            .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. })));

        // Inject Tag A's delayed upload replies while draining: ZERO false completion on queued ja2!
        for delayed in [
            pipe_start_ack_le(64),
            pipe_sack_le(0, 0),
            pipe_end_ack(),
            pipe_refresh_complete(),
        ] {
            let late = coord
                .step_turn(
                    5,
                    Some(CoordinatorEvent::Notification {
                        device_id: tag_a,
                        handle: ha,
                        generation: ga,
                        frame: delayed,
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
            assert!(
                late.is_empty(),
                "delayed upload reply during drain must be ignored"
            );
        }
        assert_eq!(
            coord.lookup_result(5, &c_a, ja2),
            ResultLookup::Pending,
            "queued upload ja2 must not falsely complete from ja1's delayed replies"
        );

        // Meanwhile Tag B completes concurrently without interference!
        let _ = coord
            .step_turn(
                6,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: tag_b,
                    handle: hb,
                    generation: gb,
                    write_id: wb_cfg,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                7,
                Some(CoordinatorEvent::Notification {
                    device_id: tag_b,
                    handle: hb,
                    generation: gb,
                    frame: valid_flex_config_chunk(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(7, &c_b, jb1),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
        assert_eq!(
            coord.lookup_result(7, &c_a, jb1),
            ResultLookup::Unauthorized
        );

        // Finish Tag A's drain -> ja2 starts on reused (ha, ga) and completes cleanly!
        let drain_done = coord
            .step_turn(
                8,
                Some(CoordinatorEvent::OrderedDrainCompleted {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    drain_token: drain_tok,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let wa2_start = drain_done
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit {
                    handle,
                    generation,
                    write_id,
                    ..
                } if *handle == ha && *generation == ga => Some(*write_id),
                _ => None,
            })
            .expect("queued ja2 must reuse live (ha, ga) after OrderedDrainCompleted");
        let _ = coord
            .step_turn(
                9,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    write_id: wa2_start,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff_d = coord
            .step_turn(
                10,
                Some(CoordinatorEvent::Notification {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    frame: pipe_start_ack_le(64),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let wa2_data = eff_d
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                11,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    write_id: wa2_data,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                12,
                Some(CoordinatorEvent::Notification {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    frame: pipe_end_ack(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                13,
                Some(CoordinatorEvent::Notification {
                    device_id: tag_a,
                    handle: ha,
                    generation: ga,
                    frame: pipe_refresh_complete(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(13, &c_a, ja2),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
    }

    // --- Part 2 (§7.2): Automatic route fallback & attempted_routes failure diagnostics ---
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("s7-2");
        let hw = HardwareKey::Serial("HW-S7-2".into());
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.19.2.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(hw.clone()),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let _ = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: ble_route("CC:CC:CC:00:00:01"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(hw),
                    target_hint: None,
                    panel_hint: None,
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();

        // 2a. LAN transient failure -> single fallback to BLE -> Completed with chosen_route & attempted_routes.
        let j_fb = coord
            .submit_job(
                1,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let eff = coord.step_turn(1, None, &mut auth).effects.into_vec();
        let (r_lan, g1) = find_connect(&eff);
        let fb_eff = coord
            .step_turn(
                2,
                Some(CoordinatorEvent::ConnectFailed {
                    device_id: dev,
                    route_id: r_lan,
                    generation: g1,
                    kind: ConnectFailureKind::Transport,
                    reason: "lan unreachable".into(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let (r_ble, g2) = find_connect(&fb_eff);
        assert_ne!(r_lan, r_ble, "must fall back from LAN to BLE");
        let h_ble = ConnectionHandle(9201);
        let eff = coord
            .step_turn(
                3,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: r_ble,
                    handle: h_ble,
                    generation: g2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                4,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h_ble,
                    generation: g2,
                    write_id: w,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                5,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h_ble,
                    generation: g2,
                    frame: valid_flex_config_chunk(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                6,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h_ble,
                    generation: g2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        match coord.lookup_result(6, &caller, j_fb) {
            ResultLookup::Completed(TerminalOutcome::Completed(res)) => {
                assert_eq!(res.chosen_route, Some(r_ble));
                assert_eq!(
                    res.attempted_routes,
                    vec![(r_lan, ConnectFailureKind::Transport)]
                );
            }
            other => panic!("expected Completed after single fallback, got {other:?}"),
        }

        // 2b. Both LAN and BLE fail -> no second fallback, failure diagnostics populated.
        let j_both = coord
            .submit_job(
                10,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let eff = coord.step_turn(10, None, &mut auth).effects.into_vec();
        let (r1, g3) = find_connect(&eff);
        let eff2 = coord
            .step_turn(
                11,
                Some(CoordinatorEvent::ConnectFailed {
                    device_id: dev,
                    route_id: r1,
                    generation: g3,
                    kind: ConnectFailureKind::Transport,
                    reason: "lan down".into(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let (r2, g4) = find_connect(&eff2);
        let eff3 = coord
            .step_turn(
                12,
                Some(CoordinatorEvent::ConnectFailed {
                    device_id: dev,
                    route_id: r2,
                    generation: g4,
                    kind: ConnectFailureKind::Subscription,
                    reason: "cccd failed".into(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(
            !eff3
                .iter()
                .any(|e| matches!(e, CoordinatorEffect::Connect { .. })),
            "must not attempt a second fallback"
        );
        match coord.lookup_result(12, &caller, j_both) {
            ResultLookup::Completed(TerminalOutcome::Failed {
                chosen_route,
                attempted_routes,
                ..
            }) => {
                assert_eq!(chosen_route, Some(r2));
                assert_eq!(
                    attempted_routes,
                    vec![
                        (r1, ConnectFailureKind::Transport),
                        (r2, ConnectFailureKind::Subscription),
                    ]
                );
            }
            other => panic!("expected Failed with attempted_routes, got {other:?}"),
        }

        // 2c. Forbidden fallback on IdentityMismatch and PermissionDenied.
        for (idx, bad_kind) in [
            (0u64, ConnectFailureKind::IdentityMismatch),
            (1u64, ConnectFailureKind::PermissionDenied),
        ] {
            let t0 = 20 + idx * 5;
            let j_nf = coord
                .submit_job(
                    t0,
                    caller.clone(),
                    CallerPermissions::default(),
                    dev,
                    RouteSelection::Automatic,
                    JobSpec::ReadConfig,
                )
                .unwrap();
            let eff = coord.step_turn(t0, None, &mut auth).effects.into_vec();
            let (r_init, g_nf) = find_connect(&eff);
            let nf_eff = coord
                .step_turn(
                    t0 + 1,
                    Some(CoordinatorEvent::ConnectFailed {
                        device_id: dev,
                        route_id: r_init,
                        generation: g_nf,
                        kind: bad_kind,
                        reason: "non-transient".into(),
                    }),
                    &mut auth,
                )
                .effects
                .into_vec();
            assert!(
                !nf_eff
                    .iter()
                    .any(|e| matches!(e, CoordinatorEffect::Connect { .. })),
                "forbidden fallback on {bad_kind:?}"
            );
            match coord.lookup_result(t0 + 1, &caller, j_nf) {
                ResultLookup::Completed(TerminalOutcome::Failed {
                    attempted_routes, ..
                }) => assert_eq!(attempted_routes, vec![(r_init, bad_kind)]),
                other => panic!("expected immediate Failed on {bad_kind:?}, got {other:?}"),
            }
        }
    }

    // --- Part 3 (§7.3): Multi-step [UploadImage, PlannedReconnect(verify_identity), UploadImage(require_auth)]
    //     with Reboot ETag invalidation, stale pre-reconnect auth clear, fresh post-reconnect auth, and competing caller ---
    {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::deferred();
        let c1 = CallerId::new("s7-3-owner");
        let c2 = CallerId::new("s7-3-competing");
        let hw = HardwareKey::Serial("HW-S7-3".into());
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: ble_route("DD:DD:DD:00:00:01"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(hw.clone()),
                    target_hint: Some(FirmwareTarget::Esp32),
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        coord.set_transfer_capabilities(
            dev,
            TransferCapabilities {
                supports_pipe: false,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: false,
            },
        );
        let new_lan = lan_route("10.19.3.1");
        let j_cmp = coord
            .submit_job(
                0,
                c1.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![
                        CompoundStep::UploadImage(UploadImageSpec {
                            frame_bytes: vec![0x11; 8],
                            width: 296,
                            height: 128,
                            want_partial: false,
                            partial_rect: None,
                            new_etag: Some(0xAAAA_0001),
                            refresh_mode: UploadRefreshMode::Full,
                            prefer_compression: false,
                            require_auth: true,
                            security: DirectSecurity::Plaintext,
                            drive_mode: None,
                        }),
                        CompoundStep::PlannedReconnect {
                            new_route: Some(new_lan.clone()),
                            verify_identity: true,
                        },
                        CompoundStep::UploadImage(UploadImageSpec {
                            frame_bytes: vec![0x22; 8],
                            width: 296,
                            height: 128,
                            want_partial: false,
                            partial_rect: None,
                            new_etag: Some(0xAAAA_0002),
                            refresh_mode: UploadRefreshMode::Full,
                            prefer_compression: false,
                            require_auth: true,
                            security: DirectSecurity::Plaintext,
                            drive_mode: None,
                        }),
                    ],
                },
            )
            .unwrap();
        // Competing caller queued across the reboot gap!
        let j_competing = coord
            .submit_job(
                0,
                c2.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();

        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (r_ble, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(9301);
        let eff = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: r_ble,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let auth_req1 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::StartAuth { request_id, .. } => Some(*request_id),
                _ => None,
            })
            .expect("pre-reboot StartAuth");
        let eff = coord
            .step_turn(
                2,
                Some(CoordinatorEvent::AuthCompleted {
                    device_id: dev,
                    generation: g1,
                    request_id: auth_req1,
                    outcome: AuthOutcome::Authenticated {
                        expires_at: None,
                        session_tag: 1,
                    },
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // Complete pre-reboot Direct UploadImage (records ETag 0xAAAA_0001).
        let w_s1 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                3,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_s1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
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
        let w_d1 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                5,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_d1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                6,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_e1 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                7,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: w_e1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                8,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                9,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![
                        wire::RESP_ACK as u8,
                        wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                    ],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // Step 0 finished -> PlannedReconnect disconnects h1/g1; competing caller MUST remain queued!
        assert_eq!(
            coord.lookup_result(9, &c2, j_competing),
            ResultLookup::Pending
        );
        let eff = coord
            .step_turn(
                10,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let (r_lan, g2) = find_connect(&eff);
        assert_eq!(
            coord.lookup_result(10, &c2, j_competing),
            ResultLookup::Pending,
            "competing caller must remain queued across the reboot gap"
        );
        let h2 = ConnectionHandle(9302);
        let eff = coord
            .step_turn(
                11,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: r_lan,
                    handle: h2,
                    generation: g2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_id = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord.ingest_discovery_at(
            12,
            DiscoveryObservation {
                route_kind: new_lan,
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(hw),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        );
        let _ = coord
            .step_turn(
                13,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    write_id: w_id,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // Matching READ_IDENT invalidates ETag with Reboot AND demands FRESH StartAuth (pre-reboot auth not reused!).
        let post_id_eff = coord
            .step_turn(
                14,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    frame: b"\x00\x46\x09\x01\x01\x34\x12\x28\x01\x80\x00\x02".to_vec(),
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert_eq!(
            coord.snapshot().devices[0].partial_state.displayed_etag(),
            None,
            "PlannedReconnect must invalidate PartialState ETag with InvalidationReason::Reboot"
        );
        let auth_req2 = post_id_eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::StartAuth { request_id, .. } => Some(*request_id),
                _ => None,
            })
            .expect("post-reconnect step with require_auth must request fresh StartAuth");
        assert_ne!(auth_req1, auth_req2);
        // Stale pre-reconnect auth completion (g1 / auth_req1) is rejected!
        assert!(coord
            .step_turn(
                15,
                Some(CoordinatorEvent::AuthCompleted {
                    device_id: dev,
                    generation: g2,
                    request_id: auth_req1,
                    outcome: AuthOutcome::Authenticated {
                        expires_at: None,
                        session_tag: 1,
                    },
                }),
                &mut auth
            )
            .effects
            .into_vec()
            .is_empty());
        // Fresh post-reconnect auth authorizes step 2 UploadImage!
        let auth2_eff = coord
            .step_turn(
                16,
                Some(CoordinatorEvent::AuthCompleted {
                    device_id: dev,
                    generation: g2,
                    request_id: auth_req2,
                    outcome: AuthOutcome::Authenticated {
                        expires_at: None,
                        session_tag: 2,
                    },
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_s2 = auth2_eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .expect("fresh auth must start post-reboot UploadImage");
        let _ = coord
            .step_turn(
                17,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    write_id: w_s2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                18,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_d2 = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                19,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    write_id: w_d2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                20,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let w_e2 = eff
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
                    handle: h2,
                    generation: g2,
                    write_id: w_e2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                22,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let comp_eff = coord
            .step_turn(
                23,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                    frame: vec![
                        wire::RESP_ACK as u8,
                        wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                    ],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(23, &c1, j_cmp),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
        assert!(
            comp_eff
                .iter()
                .any(|e| matches!(e, CoordinatorEffect::Transmit { .. })),
            "competing caller j_competing must immediately start after compound job finishes"
        );
    }

    // --- Part 4 (§7.4): Active upload across u32::MAX (`4_294_967_295` ms) `od_proto::session::Ms` wrap
    //     and non-interference of retired Job 1 deadline during active Job 2 ---
    {
        let cfg = CoordinatorConfig {
            upload_inactivity_timeout_ms: 1_000,
            ..CoordinatorConfig::default()
        };
        let mut coord = Coordinator::new(cfg, MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("s7-4");
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.19.4.1"),
                    route_caps: RouteCapabilities {
                        supports_ordered_drain: true,
                        ..RouteCapabilities::default()
                    },
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-S7-4".into())),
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
                supports_compression: false,
                supports_partial: false,
                is_1bpp: false,
            },
        );
        let t0 = u64::from(u32::MAX) - 100; // 4_294_967_195 ms
        let j1 = coord
            .submit_job(
                t0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    prefer_compression: false,
                    ..upload_spec(vec![0x44; 8], false)
                }),
            )
            .unwrap();
        let eff = coord.step_turn(t0, None, &mut auth).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(9401);
        let _ = coord
            .step_turn(
                t0 + 10,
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
        // Cancel j1 at t0 + 20 (retired inactivity deadline would have been t0 + 1010 = u32::MAX + 910).
        let c_eff = coord.cancel_job(t0 + 20, &caller, j1).unwrap();
        let tok = c_eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::BeginOrderedDrain { drain_token, .. } => Some(*drain_token),
                _ => None,
            })
            .unwrap();
        // Start j2 at t0 + 50 (still < u32::MAX) and cross u32::MAX + retired j1 deadline!
        let j2 = coord
            .submit_job(
                t0 + 50,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    prefer_compression: false,
                    ..upload_spec(vec![0x55; 8], false)
                }),
            )
            .unwrap();
        let d_eff = coord
            .step_turn(
                t0 + 60,
                Some(CoordinatorEvent::OrderedDrainCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    drain_token: tok,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let ws = d_eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        // Cross u32::MAX (`t0 + 100 == u32::MAX`) at t0 + 250!
        let _ = coord
            .step_turn(
                t0 + 250,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: ws,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                t0 + 600,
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
        let wd = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        // Cross j1's retired deadline (t0 + 1010) at t0 + 1020 -> j2 renewed at t0 + 600 so j2 stays alive!
        assert!(coord.poll_timers(t0 + 1_020).is_empty());
        let _ = coord
            .step_turn(
                t0 + 1_030,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: wd,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                t0 + 1_100,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let we = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                t0 + 1_150,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    write_id: we,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                t0 + 1_200,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord
            .step_turn(
                t0 + 1_250,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h1,
                    generation: g1,
                    frame: vec![
                        wire::RESP_ACK as u8,
                        wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                    ],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(t0 + 1_250, &caller, j2),
            ResultLookup::Completed(TerminalOutcome::Completed(_))
        ));
    }

    // --- Part 5 (§7.5): TimeoutPhase::{Auth, Write, Refresh} before/at checks and Cancelled { cleanup_completed: false } ---
    {
        let cfg = CoordinatorConfig {
            auth_timeout_ms: 40,
            write_timeout_ms: 40,
            refresh_timeout_ms: 40,
            cleanup_timeout_ms: 40,
            ..CoordinatorConfig::default()
        };
        let mut coord = Coordinator::new(cfg, MemoryStorage::default());
        let mut auth = FakeAuthenticator::deferred();
        let caller = CallerId::new("s7-5");
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.19.5.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-S7-5".into())),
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
                supports_compression: false,
                supports_partial: false,
                is_1bpp: false,
            },
        );

        // 5a. TimeoutPhase::Auth before (49) vs at (50).
        let j_auth = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0x11; 8], true)),
            )
            .unwrap();
        let eff = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (rid, g1) = find_connect(&eff);
        let h1 = ConnectionHandle(9501);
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
        assert!(coord.poll_timers(49).is_empty());
        assert!(!coord.poll_timers(50).is_empty());
        let _ = coord
            .step_turn(
                51,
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
            coord.lookup_result(51, &caller, j_auth),
            ResultLookup::Completed(TerminalOutcome::TimedOut {
                phase: TimeoutPhase::Auth,
                ..
            })
        ));

        // 5b. TimeoutPhase::Write before (99) vs at (100).
        let j_wr = coord
            .submit_job(
                55,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let eff = coord.step_turn(55, None, &mut auth).effects.into_vec();
        let (_, g2) = find_connect(&eff);
        let h2 = ConnectionHandle(9502);
        let _ = coord
            .step_turn(
                60,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h2,
                    generation: g2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(coord.poll_timers(99).is_empty());
        assert!(!coord.poll_timers(100).is_empty());
        let _ = coord
            .step_turn(
                101,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h2,
                    generation: g2,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(101, &caller, j_wr),
            ResultLookup::Completed(TerminalOutcome::TimedOut {
                phase: TimeoutPhase::Write,
                ..
            })
        ));

        // 5c. Cancelled { cleanup_completed: false } when cleanup_timeout_ms expires without Disconnected.
        let j_canc = coord
            .submit_job(
                110,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let eff = coord.step_turn(110, None, &mut auth).effects.into_vec();
        let (_, g3) = find_connect(&eff);
        let h3 = ConnectionHandle(9503);
        let _ = coord
            .step_turn(
                115,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h3,
                    generation: g3,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let _ = coord.cancel_job(120, &caller, j_canc).unwrap();
        assert_eq!(
            coord.lookup_result(159, &caller, j_canc),
            ResultLookup::Pending
        );
        let _ = coord.poll_timers(160); // 120 + 40 == 160 without Disconnected!
        assert!(matches!(
            coord.lookup_result(160, &caller, j_canc),
            ResultLookup::Completed(TerminalOutcome::Cancelled {
                cleanup_completed: false,
                ..
            })
        ));

        // 5d. TimeoutPhase::Refresh before (249) vs at (250) -> UnknownDeviceOutcome + reconciliation barrier.
        let j_ref = coord
            .submit_job(
                200,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    prefer_compression: false,
                    ..upload_spec(vec![0x77; 8], false)
                }),
            )
            .unwrap();
        let eff = coord.step_turn(200, None, &mut auth).effects.into_vec();
        let (_, g4) = find_connect(&eff);
        let h4 = ConnectionHandle(9504);
        let eff = coord
            .step_turn(
                201,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id: rid,
                    handle: h4,
                    generation: g4,
                }),
                &mut auth,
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
        let _ = coord
            .step_turn(
                202,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                    write_id: ws,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                203,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let wd = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                204,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                    write_id: wd,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let eff = coord
            .step_turn(
                205,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        let we = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = coord
            .step_turn(
                206,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                    write_id: we,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        // END ACK at t=210 enters refresh phase with refresh_timeout_ms = 40 -> deadline = 250.
        let _ = coord
            .step_turn(
                210,
                Some(CoordinatorEvent::Notification {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                    frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8],
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(coord.poll_timers(249).is_empty());
        assert!(!coord.poll_timers(250).is_empty());
        let _ = coord
            .step_turn(
                251,
                Some(CoordinatorEvent::Disconnected {
                    device_id: dev,
                    handle: h4,
                    generation: g4,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        assert!(matches!(
            coord.lookup_result(251, &caller, j_ref),
            ResultLookup::Completed(TerminalOutcome::UnknownDeviceOutcome { .. })
        ));
        assert!(
            coord.snapshot().devices[0].needs_reconciliation
                && coord.snapshot().devices[0].needs_display_baseline
        );
    }

    // --- Part 6 (§7.6): Async future Drop across await stages (queued, connecting, authenticating,
    //     awaiting ACK, awaiting refresh) with live SharedFakeClock ---
    {
        let clock = SharedFakeClock::new(0);
        let cfg = CoordinatorConfig {
            cleanup_timeout_ms: 100,
            max_global_retained_bytes: 32,
            ..CoordinatorConfig::default()
        };
        let drv = LocalCoordinatorDriver::new_with_clock(
            cfg,
            MemoryStorage::default(),
            FakeAuthenticator::deferred(),
            clock.clone(),
        );
        let caller = CallerId::new("s7-6");
        let dev = drv
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.19.6.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-S7-6".into())),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        drv.with_coordinator(|c| {
            c.set_transfer_capabilities(
                dev,
                TransferCapabilities {
                    supports_pipe: false,
                    supports_compression: false,
                    supports_partial: false,
                    is_1bpp: false,
                },
            );
        });

        // Stage 1 & 2: connecting + queued drops with live clock advanced to 500.
        let h_conn = drv
            .submit(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0x01; 16], false)),
            )
            .unwrap();
        let h_queued = drv
            .submit(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0x02; 16], false)),
            )
            .unwrap();
        let _ = drv.poll_driver(0); // h_conn is Connecting, h_queued is Queued.
        clock.set(500);
        drop(h_queued);
        drop(h_conn);
        let _ = drv.drain_pending_effects();
        assert_eq!(drv.next_deadline(), Some(600));
        let _ = drv.poll_driver(600);
        assert!(drv.snapshot().devices[0].active_job.is_none());
        assert_eq!(drv.snapshot().devices[0].queued_jobs, 0);
        assert!(drv.next_deadline().is_none_or(|d| d > 10_000));

        // Stage 3: authenticating drop with live clock at 1_000 -> full 100ms cleanup budget (expires at 1_100).
        let h_auth = drv
            .submit(
                650,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0x03; 16], true)),
            )
            .unwrap();
        let eff = drv.poll_driver(650);
        let (rid, g_a) = find_connect(&eff);
        let _ = drv.handle_event(
            651,
            CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: ConnectionHandle(9601),
                generation: g_a,
            },
        );
        clock.set(1_000);
        drop(h_auth);
        let _ = drv.drain_pending_effects();
        assert_eq!(drv.next_deadline(), Some(1_100));
        let _ = drv.poll_driver(1_100);
        assert!(drv.snapshot().devices[0].active_job.is_none());
        assert_eq!(drv.snapshot().devices[0].queued_jobs, 0);
        assert!(drv.next_deadline().is_none_or(|d| d > 10_000));

        // Stage 4: awaiting ACK drop with live clock at 2_000.
        let h_ack = drv
            .submit(
                1_200,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .unwrap();
        let eff = drv.poll_driver(1_200);
        let (_, g_k) = find_connect(&eff);
        let eff = drv.handle_event(
            1_201,
            CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: ConnectionHandle(9602),
                generation: g_k,
            },
        );
        let wk = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = drv.handle_event(
            1_202,
            CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: ConnectionHandle(9602),
                generation: g_k,
                write_id: wk,
            },
        );
        clock.set(2_000);
        drop(h_ack);
        let _ = drv.drain_pending_effects();
        assert_eq!(drv.next_deadline(), Some(2_100));
        let _ = drv.handle_event(
            2_010,
            CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: ConnectionHandle(9602),
                generation: g_k,
            },
        );
        assert!(drv.snapshot().devices[0].active_job.is_none());
        assert_eq!(drv.snapshot().devices[0].queued_jobs, 0);
        assert!(drv.next_deadline().is_none_or(|d| d > 10_000));

        // Stage 5: awaiting refresh drop with live clock at 3_000 -> reconciliation + successor completion.
        let h_ref = drv
            .submit(
                2_200,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::UploadImage(UploadImageSpec {
                    prefer_compression: false,
                    ..upload_spec(vec![0x05; 8], false)
                }),
            )
            .unwrap();
        let eff = drv.poll_driver(2_200);
        let (_, g_r) = find_connect(&eff);
        let hr = ConnectionHandle(9603);
        let eff = drv.handle_event(
            2_201,
            CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: hr,
                generation: g_r,
            },
        );
        let ws = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = drv.handle_event(
            2_202,
            CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: hr,
                generation: g_r,
                write_id: ws,
            },
        );
        let eff = drv.handle_event(
            2_203,
            CoordinatorEvent::Notification {
                device_id: dev,
                handle: hr,
                generation: g_r,
                frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8],
            },
        );
        let wd = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = drv.handle_event(
            2_204,
            CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: hr,
                generation: g_r,
                write_id: wd,
            },
        );
        let eff = drv.handle_event(
            2_205,
            CoordinatorEvent::Notification {
                device_id: dev,
                handle: hr,
                generation: g_r,
                frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8],
            },
        );
        let we = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = drv.handle_event(
            2_206,
            CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: hr,
                generation: g_r,
                write_id: we,
            },
        );
        let _ = drv.handle_event(
            2_207,
            CoordinatorEvent::Notification {
                device_id: dev,
                handle: hr,
                generation: g_r,
                frame: vec![wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8],
            },
        );
        clock.set(3_000);
        drop(h_ref);
        let _ = drv.drain_pending_effects();
        assert_eq!(drv.next_deadline(), Some(3_100));
        let _ = drv.handle_event(
            3_010,
            CoordinatorEvent::Disconnected {
                device_id: dev,
                handle: hr,
                generation: g_r,
            },
        );
        assert!(drv.snapshot().devices[0].active_job.is_none());
        assert_eq!(drv.snapshot().devices[0].queued_jobs, 0);
        assert!(drv.next_deadline().is_none_or(|d| d > 10_000));

        // Successor ReconcileState completes cleanly!
        let mut h_succ = drv
            .submit(
                3_020,
                caller,
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReconcileState,
            )
            .unwrap();
        let eff = drv.poll_driver(3_020);
        let (_, g_s) = find_connect(&eff);
        let hs = ConnectionHandle(9604);
        let eff = drv.handle_event(
            3_021,
            CoordinatorEvent::Connected {
                device_id: dev,
                route_id: rid,
                handle: hs,
                generation: g_s,
            },
        );
        let w_succ = eff
            .iter()
            .find_map(|e| match e {
                CoordinatorEffect::Transmit { write_id, .. } => Some(*write_id),
                _ => None,
            })
            .unwrap();
        let _ = drv.handle_event(
            3_022,
            CoordinatorEvent::WriteCompleted {
                device_id: dev,
                handle: hs,
                generation: g_s,
                write_id: w_succ,
            },
        );
        let _ = drv.handle_event(
            3_023,
            CoordinatorEvent::Notification {
                device_id: dev,
                handle: hs,
                generation: g_s,
                frame: valid_flex_config_chunk(),
            },
        );
        assert!(matches!(
            poll_once(&mut h_succ),
            std::task::Poll::Ready(TerminalOutcome::Completed(_))
        ));
    }

    // --- Part 7 (§7.7): Exact N and N + 1 capacity boundaries ---
    {
        let cfg = CoordinatorConfig {
            max_queued_jobs_per_device: 4,
            max_global_jobs: 2,
            max_retained_bytes_per_device: 20,
            max_global_retained_bytes: 30,
            ..CoordinatorConfig::default()
        };
        let mut coord = Coordinator::new(cfg, MemoryStorage::default());
        let caller = CallerId::new("s7-7");
        let d1 = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.19.7.1"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-S7-7A".into())),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        let d2 = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: lan_route("10.19.7.2"),
                    route_caps: RouteCapabilities::default(),
                    display_name: None,
                    hardware_key: Some(HardwareKey::Serial("HW-S7-7B".into())),
                    target_hint: None,
                    panel_hint: Some((296, 128)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();

        // DeviceBytesExceeded at N + 1 (21 > 20) while exact N (20 == 20) succeeds!
        assert_eq!(
            coord.submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                d1,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xAA; 21], false)),
            ),
            Err(RejectReason::DeviceBytesExceeded)
        );
        let j_20 = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                d1,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xAA; 20], false)),
            )
            .expect("exact N=20 device bytes must succeed");

        // GlobalBytesExceeded at N + 1 (20 + 11 = 31 > 30) while exact N (20 + 10 = 30) succeeds!
        assert_eq!(
            coord.submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                d2,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xBB; 11], false)),
            ),
            Err(RejectReason::GlobalBytesExceeded)
        );
        let _j_10 = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                d2,
                RouteSelection::Automatic,
                JobSpec::UploadImage(upload_spec(vec![0xBB; 10], false)),
            )
            .expect("exact N=30 global bytes and N=2 global jobs must succeed");

        // GlobalQueueFull at N + 1 (3rd job > max_global_jobs=2) with 0 retained bytes!
        assert_eq!(
            coord.submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                d1,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            ),
            Err(RejectReason::GlobalQueueFull)
        );
        let _ = coord.cancel_job(1, &caller, j_20).unwrap();
    }
}
