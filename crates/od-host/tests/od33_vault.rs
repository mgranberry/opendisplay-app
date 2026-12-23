//! Integration tests for `OD-33` SQLite device/key vault, transactional
//! migrations, AEAD key protection, secret redaction, safe OTA backup, and
//! real vault-backed `Authenticator` (`v1 0x0050` + `SEC2 0x0056`) with
//! session expiry and real `session_tag` tracking.

use std::collections::VecDeque;
use std::net::TcpListener;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::thread;

use embedded_io_async::{ErrorKind, ErrorType, Read, Write};
use od_crypto_rust::v1 as v1_crypto;
use od_device::control::{ControlCommitError, DeviceControl, DeviceIdentConfig};
use od_device::ota::NoopOtaSink;
use od_device::security::build_claimed_security_config;
use od_device::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::session::serve_tcp_connection;
use od_host::auth::{VaultAuthTransport, VaultAuthenticator};
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{
    MemoryStorage, RecoveryObligation, RecoveryRecord, Storage, StorageKey,
};
use od_host::coordinator::types::{
    CachedDriveCaps, CachedTagSnapshot, CallerId, CallerPermissions, ConnectionGeneration,
    ConnectionHandle, CoordinatorConfig, CoordinatorEffect, CoordinatorEvent, DeviceId,
    FailureReason, JobId, JobSpec, ResultLookup, RouteCapabilities, RouteId, RouteKind,
    RouteSelection, StepResult, TerminalOutcome,
};
use od_host::coordinator::{Coordinator, WakePlan};
use od_host::lan::{SystemAsyncClock, TcpTransport, LAN_MAX_PAYLOAD};
use od_host::sec2_client::SEC2_H2D_OVERHEAD;
use od_host::update::{AsyncClock, AsyncTransport};
use od_host::vault::{
    AeadKeyProtector, AuthProtocol, CachedDeviceConfig, ClaimState, DeviceAlias, DeviceRecord,
    DeviceVault, KeyKind, KeyMaterial, KeySlot, SharedDeviceVault, VaultError,
    CURRENT_SCHEMA_VERSION,
};
use od_proto::config::FlexBuilder;
use od_proto::drive_modes::PartialState;
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;

fn unique_temp_dir(prefix: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("od33-{prefix}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn sample_cached_snapshot() -> CachedTagSnapshot {
    CachedTagSnapshot {
        display_name: Some("Kitchen Tag".into()),
        panel_width: 800,
        panel_height: 480,
        supports_pipe: true,
        supports_compression: true,
        supports_partial: true,
        is_1bpp: true,
        drive_caps: Some(CachedDriveCaps {
            supports_fast_mono: true,
            supports_colour16: false,
            supports_rectangle: true,
            supports_hold_code: false,
            supports_partial_update: true,
            is_1bpp: true,
            color_scheme: 0,
            width: 800,
            height: 480,
            partial_requires_full_frame: false,
        }),
        drive_modes: Vec::new(),
        calibrations: Vec::new(),
        gray4_code_map: None,
        config_metadata: None,
    }
}

#[test]
fn vault_reopen_restores_devices_aliases_keys_cache_and_storage_port() {
    let dir = unique_temp_dir("reopen");
    let db_path = dir.join("vault.sqlite3");
    let master_key = [0x42u8; 16];
    let device_key_bytes = [
        0xDE, 0xAD, 0xBE, 0xEF, 0x10, 0x20, 0x30, 0x40, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB,
        0xCC,
    ];
    let hw = "aa:bb:cc:dd:ee:ff";

    // Session 1: write device, aliases, AEAD-wrapped key, config cache, and coordinator storage.
    {
        let protector = Arc::new(AeadKeyProtector::new(master_key));
        let mut vault = DeviceVault::open_with_protector(&db_path, protector).expect("open vault");
        assert_eq!(vault.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);

        vault
            .upsert_device(&DeviceRecord {
                hardware_key: hw.into(),
                display_name: Some("Kitchen Tag".into()),
                firmware_version: Some("3.1.0".into()),
                claim_state: ClaimState::Claimed,
                auth_protocol: AuthProtocol::Sec2Ecdh,
                session_ttl_ms: Some(120_000),
                updated_at_ms: 1_000,
            })
            .unwrap();
        vault
            .upsert_alias(&DeviceAlias {
                route_key: "ble:AA:BB:CC:DD:EE:FF".into(),
                hardware_key: hw.into(),
                route_kind: "ble".into(),
                last_seen_ms: 1_001,
            })
            .unwrap();
        vault
            .upsert_alias(&DeviceAlias {
                route_key: "lan:192.168.88.50:2446".into(),
                hardware_key: hw.into(),
                route_kind: "lan".into(),
                last_seen_ms: 1_002,
            })
            .unwrap();

        let gen = vault
            .put_key(
                hw,
                KeySlot::PRIMARY,
                KeyKind::Sec2Master,
                &KeyMaterial::from_bytes(device_key_bytes),
                1_003,
            )
            .unwrap();
        assert_eq!(gen, 1);

        vault
            .save_config_cache(&CachedDeviceConfig {
                hardware_key: hw.into(),
                snapshot: sample_cached_snapshot(),
                raw_config: Some(vec![0x01, 0x02, 0x03, 0x04]),
                config_revision: 7,
                validated_at_ms: 1_004,
                needs_reboot_after_write: false,
            })
            .unwrap();

        let mut shared = SharedDeviceVault::new(vault);
        let skey = StorageKey::Hardware(HardwareKey::Serial(hw.into()));
        let mut pst = PartialState::new();
        pst.record_full_refresh(Some(0x1234_5678));
        shared.save_partial_state(&skey, pst);
        shared.save_recovery_record(RecoveryRecord {
            job_id: JobId(9),
            key: skey.clone(),
            step_index: 1,
            obligation: RecoveryObligation::ConfirmDisplayBaseline,
            reason: "uncertain_disconnect".into(),
            recorded_at_ms: 1_005,
        });
    }

    // Verify plaintext secret bytes never appear on disk in SQLite file.
    let raw_db_bytes = std::fs::read(&db_path).expect("read sqlite file");
    assert!(
        !raw_db_bytes
            .windows(device_key_bytes.len())
            .any(|w| w == device_key_bytes),
        "raw AEAD-protected key bytes must never appear in SQLite file"
    );

    // Session 2: reopen with wrong master key -> fails closed on key unwrap.
    {
        let wrong_protector = Arc::new(AeadKeyProtector::new([0x99u8; 16]));
        let vault = DeviceVault::open_with_protector(&db_path, wrong_protector).unwrap();
        let err = vault.get_key(hw, KeySlot::PRIMARY).unwrap_err();
        assert!(matches!(err, VaultError::KeyProtection(_)), "got {err:?}");
    }

    // Session 3: reopen with correct master key -> restores all records identically.
    {
        let protector = Arc::new(AeadKeyProtector::new(master_key));
        let shared = SharedDeviceVault::open_with_protector(&db_path, protector).unwrap();
        shared.with_vault(|v| {
            let dev = v.get_device(hw).unwrap().expect("device restored");
            assert_eq!(dev.display_name.as_deref(), Some("Kitchen Tag"));
            assert_eq!(dev.claim_state, ClaimState::Claimed);
            assert_eq!(dev.auth_protocol, AuthProtocol::Sec2Ecdh);
            assert_eq!(dev.session_ttl_ms, Some(120_000));

            assert_eq!(
                v.resolve_hardware_key("ble:AA:BB:CC:DD:EE:FF")
                    .unwrap()
                    .as_deref(),
                Some(hw)
            );
            assert_eq!(
                v.resolve_hardware_key("lan:192.168.88.50:2446")
                    .unwrap()
                    .as_deref(),
                Some(hw)
            );
            assert_eq!(v.aliases_for_device(hw).unwrap().len(), 2);

            let (kind, mat, gen) = v
                .get_key(hw, KeySlot::PRIMARY)
                .unwrap()
                .expect("key restored");
            assert_eq!(kind, KeyKind::Sec2Master);
            assert_eq!(mat.expose_bytes(), &device_key_bytes);
            assert_eq!(gen, 1);

            let cached = v
                .load_config_cache(hw)
                .unwrap()
                .expect("config cache restored");
            assert_eq!(cached.snapshot.panel_width, 800);
            assert_eq!(cached.snapshot.panel_height, 480);
            assert_eq!(cached.config_revision, 7);
            assert_eq!(
                cached.raw_config.as_deref(),
                Some(&[0x01, 0x02, 0x03, 0x04][..])
            );
            assert!(!cached.needs_reboot_after_write);
        });

        let skey = StorageKey::Hardware(HardwareKey::Serial(hw.into()));
        let pst = shared
            .load_partial_state(&skey)
            .expect("partial state restored");
        assert_eq!(pst.displayed_etag(), Some(0x1234_5678));
        let recs = shared.load_recovery_records(&skey);
        assert_eq!(recs.len(), 1);
        assert_eq!(
            recs[0].obligation,
            RecoveryObligation::ConfirmDisplayBaseline
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failed_migration_and_write_errors_leave_previous_records_intact() {
    let dir = unique_temp_dir("rollback");
    let db_path = dir.join("vault.sqlite3");
    let hw = "11:22:33:44:55:66";
    let key = KeyMaterial::from_bytes([0xAB; 16]);

    let mut vault = DeviceVault::open(&db_path).unwrap();
    let gen = vault
        .record_claim(
            hw,
            AuthProtocol::Sec2Ecdh,
            KeySlot::PRIMARY,
            KeyKind::Sec2Master,
            &key,
            Some(60_000),
            500,
        )
        .unwrap();
    assert_eq!(gen, 1);

    // Simulate an interrupted/broken v1 -> v2 migration that modifies tables then fails.
    let mig_err = vault
        .run_migration_step(
            1,
            2,
            "DELETE FROM devices; \
             CREATE TABLE should_roll_back (x INTEGER); \
             INSERT INTO nonexistent_table_causes_rollback VALUES (1);",
        )
        .unwrap_err();
    assert!(
        matches!(mig_err, VaultError::MigrationFailed { from: 1, to: 2, .. }),
        "unexpected error: {mig_err:?}"
    );
    assert_eq!(vault.schema_version().unwrap(), 1);

    // Previous usable records must still be completely intact!
    let dev = vault
        .get_device(hw)
        .unwrap()
        .expect("device survived rollback");
    assert_eq!(dev.claim_state, ClaimState::Claimed);
    let (_, restored_key, restored_gen) = vault
        .get_key(hw, KeySlot::PRIMARY)
        .unwrap()
        .expect("key survived rollback");
    assert_eq!(restored_key.expose_bytes(), key.expose_bytes());
    assert_eq!(restored_gen, 1);

    // Invalid write leaves prior state intact.
    let bad = vault.upsert_device(&DeviceRecord {
        hardware_key: "   ".into(),
        display_name: None,
        firmware_version: None,
        claim_state: ClaimState::Unclaimed,
        auth_protocol: AuthProtocol::None,
        session_ttl_ms: None,
        updated_at_ms: 999,
    });
    assert!(matches!(bad, Err(VaultError::InvalidInput(_))));
    assert_eq!(vault.list_devices().unwrap().len(), 1);

    // Reopening from disk confirms durability.
    drop(vault);
    let reopened = DeviceVault::open(&db_path).unwrap();
    assert_eq!(reopened.schema_version().unwrap(), 1);
    assert!(reopened.get_device(hw).unwrap().is_some());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn secret_redaction_backup_and_key_rotation_require_reboot() {
    let dir = unique_temp_dir("redact-backup");
    let db_path = dir.join("vault.sqlite3");
    let backup_path = dir.join("ota-backup.sqlite3");
    let hw = "ca:fe:ba:be:00:01";
    let secret_bytes = [
        0x7F, 0xE1, 0xA9, 0x3C, 0x54, 0xD2, 0x8B, 0x19, 0x6A, 0xC3, 0x0E, 0xF7, 0x41, 0x92, 0xB5,
        0x28,
    ];
    let secret = KeyMaterial::from_bytes(secret_bytes);
    let protector = AeadKeyProtector::new([0x13; 16]);

    // Debug representations must redact secrets.
    let key_dbg = format!("{secret:?}");
    assert!(key_dbg.contains("REDACTED"), "key_dbg={key_dbg}");
    assert!(!key_dbg.contains("7f") && !key_dbg.contains("127") && !key_dbg.contains("225"));
    let prot_dbg = format!("{protector:?}");
    assert!(prot_dbg.contains("REDACTED"), "prot_dbg={prot_dbg}");
    assert!(!prot_dbg.contains("19"));

    let mut vault = DeviceVault::open_with_protector(&db_path, Arc::new(protector)).unwrap();
    vault
        .record_claim(
            hw,
            AuthProtocol::Sec2Ecdh,
            KeySlot::PRIMARY,
            KeyKind::Sec2Master,
            &secret,
            Some(90_000),
            100,
        )
        .unwrap();
    vault
        .save_config_cache(&CachedDeviceConfig {
            hardware_key: hw.into(),
            snapshot: sample_cached_snapshot(),
            raw_config: None,
            config_revision: 1,
            validated_at_ms: 101,
            needs_reboot_after_write: false,
        })
        .unwrap();

    // Redacted UI/Flutter summary and metadata export must not leak key bytes.
    let summary = vault.device_summary(hw).unwrap().expect("summary");
    assert_eq!(summary.key_slots.len(), 1);
    assert_eq!(summary.key_slots[0].slot, KeySlot::PRIMARY);
    assert_eq!(summary.key_slots[0].generation, 1);
    assert!(summary.has_cached_config);
    assert!(!summary.needs_reboot_after_write);

    let exported = vault.export_redacted_metadata_json().unwrap();
    assert!(exported.contains(hw));
    assert!(exported.contains("sec2_master"));
    assert!(!exported.contains("7fe1a93c"));
    assert!(!exported.contains("127, 225"));

    // Safe OTA online backup before rotation.
    vault.backup_to_path(&backup_path).unwrap();

    // Rotate key -> bumps generation and sets needs_reboot_after_write = true.
    let rotated_secret = KeyMaterial::from_bytes([0x5A; 16]);
    let new_gen = vault
        .replace_key_and_require_reboot(
            hw,
            KeySlot::PRIMARY,
            KeyKind::Sec2Master,
            &rotated_secret,
            200,
        )
        .unwrap();
    assert_eq!(new_gen, 2);
    let cached_after = vault.load_config_cache(hw).unwrap().unwrap();
    assert!(cached_after.needs_reboot_after_write);
    assert_eq!(cached_after.config_revision, 2);

    // Backup still has generation 1 and the original pre-rotation key!
    let backup_vault =
        DeviceVault::open_with_protector(&backup_path, Arc::new(AeadKeyProtector::new([0x13; 16])))
            .unwrap();
    let (_, bk_key, bk_gen) = backup_vault.get_key(hw, KeySlot::PRIMARY).unwrap().unwrap();
    assert_eq!(bk_gen, 1);
    assert_eq!(bk_key.expose_bytes(), &secret_bytes);

    let _ = std::fs::remove_dir_all(&dir);
}

// ── Real v1 (0x0050) Authenticator + Expiry + Session Tag Test ───────────────

struct V1MockDeviceTransport {
    psk: [u8; 16],
    server_nonce: [u8; 16],
    device_id_bytes: [u8; 4],
    auth_handshakes: usize,
    authenticated: bool,
    events: VecDeque<CoordinatorEvent>,
}

impl V1MockDeviceTransport {
    fn new(psk: [u8; 16]) -> Self {
        Self {
            psk,
            server_nonce: [0x33; 16],
            device_id_bytes: *b"ODV1",
            auth_handshakes: 0,
            authenticated: false,
            events: VecDeque::new(),
        }
    }
}

impl AsyncTransport for V1MockDeviceTransport {
    async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, _now_ms: u64) {
        for eff in effects {
            match eff {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    generation,
                    ..
                } => {
                    self.authenticated = false;
                    self.events.push_back(CoordinatorEvent::Connected {
                        device_id,
                        route_id,
                        handle: ConnectionHandle(1),
                        generation,
                    });
                }
                CoordinatorEffect::Disconnect {
                    device_id,
                    handle,
                    generation,
                } => {
                    self.authenticated = false;
                    self.events.push_back(CoordinatorEvent::Disconnected {
                        device_id,
                        handle,
                        generation,
                    });
                }
                CoordinatorEffect::Transmit {
                    device_id,
                    handle,
                    generation,
                    write_id,
                    frame,
                } => {
                    self.events.push_back(CoordinatorEvent::WriteCompleted {
                        device_id,
                        handle,
                        generation,
                        write_id,
                    });
                    if frame == [0x00, wire::CMD_AUTHENTICATE as u8] {
                        let mut reply = Vec::with_capacity(23);
                        reply.extend_from_slice(&[
                            wire::RESP_ACK as u8,
                            wire::CMD_AUTHENTICATE as u8,
                            wire::AUTH_STATUS_CHALLENGE as u8,
                        ]);
                        reply.extend_from_slice(&self.server_nonce);
                        reply.extend_from_slice(&self.device_id_bytes);
                        self.events.push_back(CoordinatorEvent::Notification {
                            device_id,
                            handle,
                            generation,
                            frame: reply,
                        });
                    } else if frame.len() == 34
                        && frame[0] == 0x00
                        && frame[1] == wire::CMD_AUTHENTICATE as u8
                    {
                        let client_nonce: [u8; 16] = frame[2..18].try_into().unwrap();
                        let client_mac: [u8; 16] = frame[18..34].try_into().unwrap();
                        let expected = v1_crypto::challenge_response(
                            &self.psk,
                            &self.server_nonce,
                            &client_nonce,
                            &self.device_id_bytes,
                        );
                        if client_mac == expected {
                            self.authenticated = true;
                            self.auth_handshakes += 1;
                            let sess_key = v1_crypto::derive_session_key(
                                &self.psk,
                                &client_nonce,
                                &self.server_nonce,
                                &self.device_id_bytes,
                            );
                            let proof = v1_crypto::server_proof(
                                &sess_key,
                                &self.server_nonce,
                                &client_nonce,
                                &self.device_id_bytes,
                            );
                            let mut reply = Vec::with_capacity(19);
                            reply.extend_from_slice(&[
                                wire::RESP_ACK as u8,
                                wire::CMD_AUTHENTICATE as u8,
                                wire::AUTH_STATUS_SUCCESS as u8,
                            ]);
                            reply.extend_from_slice(&proof);
                            self.events.push_back(CoordinatorEvent::Notification {
                                device_id,
                                handle,
                                generation,
                                frame: reply,
                            });
                        } else {
                            self.events.push_back(CoordinatorEvent::Notification {
                                device_id,
                                handle,
                                generation,
                                frame: vec![
                                    wire::RESP_ACK as u8,
                                    wire::CMD_AUTHENTICATE as u8,
                                    wire::AUTH_STATUS_FAILED as u8,
                                ],
                            });
                        }
                    } else if frame == [0x00, wire::CMD_READ_IDENT as u8] {
                        assert!(
                            self.authenticated,
                            "protected ReadIdent must not execute before v1 0x0050 auth"
                        );
                        let mut reply = vec![
                            wire::RESP_ACK as u8,
                            wire::CMD_READ_IDENT as u8,
                            1, // protocol_minor
                            2, // Esp32
                            1, // display count
                        ];
                        reply.extend_from_slice(&39u16.to_le_bytes()); // panel_ic_type
                        reply.extend_from_slice(&296u16.to_le_bytes()); // width
                        reply.extend_from_slice(&128u16.to_le_bytes()); // height
                        reply.push(0); // Mono1Bpp
                        self.events.push_back(CoordinatorEvent::Notification {
                            device_id,
                            handle,
                            generation,
                            frame: reply,
                        });
                    }
                }
                _ => {}
            }
        }
    }

    async fn next_event(&mut self) -> Option<CoordinatorEvent> {
        self.events.pop_front()
    }
}

fn block_on_single<F: std::future::Future>(fut: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut fut = pin!(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => return val,
            Poll::Pending => thread::sleep(std::time::Duration::from_millis(1)),
        }
    }
}

#[test]
fn vault_authenticator_v1_0x0050_authenticates_enforces_expiry_and_rejects_wrong_key() {
    let psk = [0xA5; 16];
    let hw = "v1-tag-01";
    let vault = SharedDeviceVault::open_in_memory().unwrap();
    vault.with_vault(|v| {
        v.record_claim(
            hw,
            AuthProtocol::V1Challenge,
            KeySlot::PRIMARY,
            KeyKind::V1Psk,
            &KeyMaterial::from_bytes(psk),
            Some(5_000), // 5-second TTL
            0,
        )
        .unwrap();
    });

    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Lan {
                    host: "127.0.0.1".into(),
                    port: 2446,
                },
                route_caps: RouteCapabilities::default(),
                display_name: Some(hw.into()),
                hardware_key: Some(HardwareKey::Serial(hw.into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();

    let mut auth = VaultAuthenticator::with_vault(vault.clone());
    auth.bind_device(dev, hw);
    assert!(auth.device_requires_auth(dev));

    let mut transport =
        VaultAuthTransport::new(V1MockDeviceTransport::new(psk), auth.auth_handle(), 244);
    let caller = CallerId::new("v1-test");
    let perms = CallerPermissions {
        require_auth: true,
        ..CallerPermissions::default()
    };

    // Job 1 at t = 1000 ms -> triggers real 0x0050 handshake, expires_at = 6000 ms.
    let job1 = coord
        .submit_job(
            1_000,
            caller.clone(),
            perms,
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadIdent,
        )
        .unwrap();
    let mut now = 1_000u64;
    let mut pending = None;
    let out1 = block_on_single(async {
        loop {
            let turn = coord.step_turn(now, pending.take(), &mut auth);
            let eff = turn.effects.into_vec();
            if !eff.is_empty() {
                transport.dispatch(eff, now).await;
            }
            if let ResultLookup::Completed(out) = coord.lookup_result(now, &caller, job1) {
                break out;
            }
            pending = transport.next_event().await;
        }
    });
    assert!(
        matches!(out1, TerminalOutcome::Completed(_)),
        "job1={out1:?}"
    );
    let tag1 = coord.active_auth_session_tag(dev).expect("session_tag set");
    assert_eq!(coord.active_auth_expires_at(dev), Some(6_000));
    assert_eq!(transport.inner().auth_handshakes, 1);

    // Advance past expires_at (t = 6_000 ms) -> coordinator expires AuthSlot!
    now = 6_000;
    let _ = coord.step_turn(now, None, &mut auth);
    assert_eq!(
        coord.active_auth_session_tag(dev),
        None,
        "expired session must clear AuthSlot"
    );

    // Job 2 at t = 6_100 ms -> forces fresh 0x0050 re-auth with a NEW session_tag!
    now = 6_100;
    let job2 = coord
        .submit_job(
            now,
            caller.clone(),
            perms,
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadIdent,
        )
        .unwrap();
    let mut pending = None;
    let out2 = block_on_single(async {
        loop {
            let turn = coord.step_turn(now, pending.take(), &mut auth);
            let eff = turn.effects.into_vec();
            if !eff.is_empty() {
                transport.dispatch(eff, now).await;
            }
            if let ResultLookup::Completed(out) = coord.lookup_result(now, &caller, job2) {
                break out;
            }
            pending = transport.next_event().await;
        }
    });
    assert!(
        matches!(out2, TerminalOutcome::Completed(_)),
        "job2={out2:?}"
    );
    let tag2 = coord
        .active_auth_session_tag(dev)
        .expect("fresh session_tag");
    assert!(
        tag2 > tag1,
        "re-auth must allocate a new monotonic session_tag"
    );
    assert_eq!(coord.active_auth_expires_at(dev), Some(11_100));
    assert_eq!(transport.inner().auth_handshakes, 2);

    // Negative check: wrong key in vault fails authentication with FailureReason::AuthFailed.
    vault.with_vault(|v| {
        v.put_key(
            hw,
            KeySlot::PRIMARY,
            KeyKind::V1Psk,
            &KeyMaterial::from_bytes([0x00; 16]),
            12_000,
        )
        .unwrap();
    });
    now = 12_000; // expire tag2 first
    let _ = coord.step_turn(now, None, &mut auth);
    let job3 = coord
        .submit_job(
            now,
            caller.clone(),
            perms,
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadIdent,
        )
        .unwrap();
    let mut pending = None;
    let out3 = block_on_single(async {
        loop {
            let turn = coord.step_turn(now, pending.take(), &mut auth);
            let eff = turn.effects.into_vec();
            if !eff.is_empty() {
                transport.dispatch(eff, now).await;
            }
            if let ResultLookup::Completed(out) = coord.lookup_result(now, &caller, job3) {
                break out;
            }
            pending = transport.next_event().await;
        }
    });
    assert!(
        matches!(
            out3,
            TerminalOutcome::Failed {
                reason: FailureReason::AuthFailed(_),
                ..
            }
        ),
        "wrong v1 key must fail with AuthFailed, got {out3:?}"
    );
}

// ── Real SEC2 (0x0054/0x0056 + SECTION 10) VaultAuthenticator Loopback Test ──

struct StdTcpStream(std::net::TcpStream);

impl ErrorType for StdTcpStream {
    type Error = ErrorKind;
}

impl Read for StdTcpStream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        std::io::Read::read(&mut self.0, buf).map_err(|_| ErrorKind::Other)
    }
}

impl Write for StdTcpStream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        std::io::Write::write(&mut self.0, buf).map_err(|_| ErrorKind::Other)
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        std::io::Write::flush(&mut self.0).map_err(|_| ErrorKind::Other)
    }
}

struct NoopSink;

impl DisplaySink for NoopSink {
    type Error = ();
    async fn begin_frame(
        &mut self,
        _: DisplayConfiguration,
        _: Option<PartialRect>,
    ) -> Result<(), ()> {
        Ok(())
    }
    async fn write_chunk(&mut self, _: usize, _: &[u8]) -> Result<(), ()> {
        Ok(())
    }
    async fn refresh(&mut self, _: RefreshMode) -> Result<(), ()> {
        Ok(())
    }
    async fn abort(&mut self) {}
}

struct TestControl {
    display: DisplayConfiguration,
    config: Vec<u8>,
    uid: [u8; 8],
    rng_state: u64,
}

impl od_device::control::BoardCrypto for TestControl {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        for b in dest.iter_mut() {
            self.rng_state = self
                .rng_state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (self.rng_state >> 32) as u8;
        }
        true
    }

    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        &od_crypto_rust::SoftwareAes128
    }

    fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
        &od_crypto_rust::sec2::ecdh::SoftwareP256
    }

    fn sec2_uid(&self) -> [u8; 8] {
        self.uid
    }
}

impl DeviceControl for TestControl {
    type Crypto = Self;
    fn board_crypto(&self) -> &Self::Crypto {
        self
    }
    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        self
    }
    fn ident(&self) -> DeviceIdentConfig {
        DeviceIdentConfig {
            display: self.display,
            target: FirmwareTarget::Esp32,
            panel_ic_type: 39,
            board: Some("od33-sec2-test"),
        }
    }
    fn current_config(&self) -> &[u8] {
        &self.config
    }
    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError> {
        self.config = blob.to_vec();
        Ok(())
    }
    fn reboot(&mut self) -> ! {
        unreachable!("reboot not expected")
    }
}

fn spawn_locked_sec2_server(master_key: [u8; 16]) -> (String, thread::JoinHandle<()>) {
    let display = DisplayConfiguration {
        width: 32,
        height: 16,
        color_scheme: 0,
        supports_partial: true,
    };
    let mut base_buf = [0u8; 256];
    let mut builder = FlexBuilder::new(&mut base_buf).unwrap();
    let pad = [0x3Cu8; 120];
    builder.push_raw(0xF0, &pad).unwrap();
    let base_bytes = builder.finish().unwrap().to_vec();
    let mut locked_buf = [0u8; 384];
    let config = build_claimed_security_config(&master_key, 60, &base_bytes, &mut locked_buf)
        .unwrap()
        .to_vec();

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let endpoint = format!("127.0.0.1:{}", addr.port());

    let handle = thread::spawn(move || {
        // Serve two sequential client connections (valid key + wrong key).
        for _ in 0..2 {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            let mut device: SharedDevice<4096> = SharedDevice::new(display).unwrap();
            let mut sink = NoopSink;
            let mut control = TestControl {
                display,
                config: config.clone(),
                uid: [0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80],
                rng_state: 0x1234_5678_9ABC_DEF0,
            };
            let mut ota_sink = NoopOtaSink;
            let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
            let mut tcp = StdTcpStream(stream);
            let mut rx_buf = [0u8; 512];
            let mut chunk_buf = [0u8; 512];
            let mut scratch = [0u8; 1024];
            let mut t_ms = 1_000u64;
            let _ = block_on_single(serve_tcp_connection(
                &mut tcp,
                &mut device,
                &mut sink,
                &mut control,
                &mut ota_sink,
                &mut cadence,
                &mut rx_buf,
                &mut chunk_buf,
                &mut scratch,
                || {
                    t_ms += 1;
                    t_ms
                },
            ));
        }
    });
    (endpoint, handle)
}

#[test]
fn vault_authenticator_sec2_0x0056_authenticates_locked_device_and_rejects_wrong_key() {
    let master_key = [0x3Cu8; 16];
    let (endpoint, server_handle) = spawn_locked_sec2_server(master_key);
    let port: u16 = endpoint.split(':').nth(1).unwrap().parse().unwrap();

    // 1. Store valid SEC2 master key in SQLite vault and read locked config.
    let vault = SharedDeviceVault::open_in_memory().unwrap();
    vault.with_vault(|v| {
        v.record_claim(
            &endpoint,
            AuthProtocol::Sec2Ecdh,
            KeySlot::PRIMARY,
            KeyKind::Sec2Master,
            &KeyMaterial::from_bytes(master_key),
            Some(30_000),
            0,
        )
        .unwrap();
    });

    let run_read_config =
        |vault: SharedDeviceVault| -> (TerminalOutcome, Option<u64>, Option<u64>) {
            let mut coord =
                Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
            let dev = coord
                .ingest_discovery_at(
                    0,
                    DiscoveryObservation {
                        route_kind: RouteKind::Lan {
                            host: "127.0.0.1".into(),
                            port,
                        },
                        route_caps: RouteCapabilities {
                            max_payload: LAN_MAX_PAYLOAD - SEC2_H2D_OVERHEAD,
                            supports_encryption: true,
                            ..RouteCapabilities::default()
                        },
                        display_name: Some(endpoint.clone()),
                        hardware_key: Some(HardwareKey::Serial(endpoint.clone())),
                        target_hint: None,
                        panel_hint: None,
                        payload: DiscoveryPayload::None,
                    },
                )
                .unwrap();
            let mut auth = VaultAuthenticator::with_vault(vault);
            auth.bind_device(dev, &endpoint);
            assert!(auth.device_requires_auth(dev));

            let clock = SystemAsyncClock::new();
            let raw_transport = TcpTransport::new(endpoint.clone(), clock.clone());
            let mut transport =
                VaultAuthTransport::new(raw_transport, auth.auth_handle(), LAN_MAX_PAYLOAD);

            let caller = CallerId::new("sec2-vault-test");
            let job = coord
                .submit_job(
                    clock.now_ms(),
                    caller.clone(),
                    CallerPermissions {
                        require_auth: true,
                        ..CallerPermissions::default()
                    },
                    dev,
                    RouteSelection::Automatic,
                    JobSpec::ReadConfig,
                )
                .unwrap();

            let mut pending = None;
            let out = block_on_single(async {
                loop {
                    let now_ms = clock.now_ms();
                    let turn = coord.step_turn(now_ms, pending.take(), &mut auth);
                    let eff = turn.effects.into_vec();
                    if !eff.is_empty() {
                        transport.dispatch(eff, now_ms).await;
                    }
                    if let ResultLookup::Completed(outcome) =
                        coord.lookup_result(now_ms, &caller, job)
                    {
                        break outcome;
                    }
                    match turn.next_wake {
                        WakePlan::Ready => continue,
                        WakePlan::WaitUntil(_) | WakePlan::Parked => {
                            pending = transport.next_event().await;
                            if pending.is_none() {
                                break TerminalOutcome::Failed {
                                    reason: FailureReason::Transport("closed".into()),
                                    outcome_uncertain: false,
                                    chosen_route: None,
                                    attempted_routes: Vec::new(),
                                };
                            }
                        }
                    }
                }
            });
            let tag = coord.active_auth_session_tag(dev);
            let exp = coord.active_auth_expires_at(dev);
            (out, tag, exp)
        };

    let (ok_outcome, tag, exp) = run_read_config(vault.clone());
    match ok_outcome {
        TerminalOutcome::Completed(res) => {
            assert!(
                res.steps
                    .iter()
                    .any(|s| matches!(s, StepResult::ConfigRead { raw_config, .. } if !raw_config.is_empty())),
                "expected non-empty encrypted ConfigRead, got {res:?}"
            );
        }
        other => panic!("expected SEC2 vault ReadConfig to succeed, got {other:?}"),
    }
    assert!(tag.is_some_and(|t| t >= 1), "expected real session_tag");
    assert!(exp.is_some(), "expected bounded expires_at");

    // 2. Replace key in vault with wrong key -> SEC2 handshake must fail with AuthFailed!
    vault.with_vault(|v| {
        v.put_key(
            &endpoint,
            KeySlot::PRIMARY,
            KeyKind::Sec2Master,
            &KeyMaterial::from_bytes([0xEE; 16]),
            1_000,
        )
        .unwrap();
    });
    let (bad_outcome, _, _) = run_read_config(vault.clone());
    assert!(
        matches!(
            bad_outcome,
            TerminalOutcome::Failed {
                reason: FailureReason::AuthFailed(_),
                ..
            }
        ),
        "wrong SEC2 key must fail with AuthFailed, got {bad_outcome:?}"
    );

    // 3. Delete key for claimed device -> fails closed immediately in begin_auth.
    vault.with_vault(|v| {
        assert!(v.delete_key(&endpoint, KeySlot::PRIMARY).unwrap());
    });
    let mut auth_missing = VaultAuthenticator::with_vault(vault);
    auth_missing.bind_device(DeviceId(1), &endpoint);
    let immediate = od_host::coordinator::ports::Authenticator::begin_auth(
        &mut auth_missing,
        DeviceId(1),
        ConnectionGeneration(1),
        od_host::coordinator::types::AuthRequestId(1),
        100,
    );
    assert!(
        matches!(
            immediate,
            Some(od_host::coordinator::ports::AuthOutcome::Failed(_))
        ),
        "claimed device with missing key must fail closed, got {immediate:?}"
    );

    let _ = server_handle.join();
    let _ = RouteId(0);
}

#[test]
fn open_protected_migrates_plaintext_rows_to_aead_and_scrubs_raw_sqlite_bytes() {
    let dir = unique_temp_dir("open_protected_migration");
    let db_path = dir.join("device_vault.sqlite3");
    let key_path = od_host::vault::protector::local_master_key_path(&db_path);
    let secret_bytes: [u8; 16] = [
        0x10, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0xFE, 0xDC, 0xBA, 0x98, 0x76, 0x54, 0x32,
        0x10,
    ];

    // 1. Seed a legacy plaintext vault (simulating pre-migration on-device state).
    {
        let mut legacy = DeviceVault::open(&db_path).expect("open legacy plaintext vault");
        legacy
            .record_claim(
                "16:63:93:f6:8f:a5",
                AuthProtocol::Sec2Ecdh,
                KeySlot::PRIMARY,
                KeyKind::Sec2Master,
                &KeyMaterial::from_bytes(secret_bytes),
                Some(300_000),
                10_000,
            )
            .expect("record legacy plaintext claim");
    }
    assert!(
        !key_path.exists(),
        "legacy plaintext open must not create master key file"
    );

    // Confirm raw SQLite file (or WAL) contains the plaintext key before migration.
    let contains_secret = |path: &std::path::Path| -> bool {
        std::fs::read(path)
            .map(|bytes| bytes.windows(secret_bytes.len()).any(|w| w == secret_bytes))
            .unwrap_or(false)
    };
    let wal_path = db_path.with_extension("sqlite3-wal");
    assert!(
        contains_secret(&db_path) || contains_secret(&wal_path),
        "legacy plaintext vault should contain raw key bytes before migration"
    );

    // 2. Open via SharedDeviceVault::open_protected -> creates 0600 32-byte key file
    //    and transparently migrates legacy plaintext row to AEAD.
    {
        let protected =
            SharedDeviceVault::open_protected(&db_path).expect("open_protected migrates vault");
        assert!(key_path.exists(), "master key file must be created");
        let meta = std::fs::metadata(&key_path).expect("key metadata");
        assert_eq!(meta.len(), 32, "master key file must be exactly 32 bytes");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                meta.permissions().mode() & 0o777,
                0o600,
                "master key file must have 0600 permissions"
            );
        }

        let (kind, mat, gen) = protected
            .with_vault(|v| v.get_key("16:63:93:f6:8f:a5", KeySlot::PRIMARY))
            .expect("get_key")
            .expect("migrated key must exist");
        assert_eq!(kind, KeyKind::Sec2Master);
        assert_eq!(gen, 1);
        assert_eq!(mat.expose_bytes(), &secret_bytes);
    }

    // 3. Raw SQLite bytes (and WAL) must no longer contain the plaintext key.
    assert!(
        !contains_secret(&db_path),
        "raw SQLite file must not contain plaintext key bytes after AEAD migration"
    );
    assert!(
        !contains_secret(&wal_path),
        "SQLite WAL must not contain plaintext key bytes after AEAD migration"
    );

    // 4. Re-opening via open_protected still reads the migrated key verbatim.
    let reopened =
        SharedDeviceVault::open_protected(&db_path).expect("reopen_protected after migration");
    let (kind, mat, gen) = reopened
        .with_vault(|v| v.get_key("16:63:93:f6:8f:a5", KeySlot::PRIMARY))
        .expect("reopen get_key")
        .expect("key present after reopen");
    assert_eq!(kind, KeyKind::Sec2Master);
    assert_eq!(gen, 1);
    assert_eq!(mat.expose_bytes(), &secret_bytes);

    let _ = std::fs::remove_dir_all(&dir);
}
