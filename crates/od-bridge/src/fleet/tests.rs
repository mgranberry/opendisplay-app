use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

use od_proto::crypto::CRYPTO_KEY_LEN;

use super::*;

pub(crate) fn vault_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn unique_test_store_path(name: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("od50_fleet_{name}_{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("mirror_state_v1.json")
        .to_string_lossy()
        .into_owned()
}

#[cfg(not(target_arch = "wasm32"))]
struct InMemorySec2ClaimLink {
    uid: [u8; 8],
    state: u32,
    claim_dev: od_crypto_rust::handshake::Sec2ClaimDevice,
    reasm: od_crypto_rust::handshake::Sec2Reassembler,
    k_new: [u8; CRYPTO_KEY_LEN],
    rx_queue: VecDeque<Vec<u8>>,
    frag_max: usize,
}

#[cfg(not(target_arch = "wasm32"))]
impl InMemorySec2ClaimLink {
    fn new_unclaimed(uid: [u8; 8], k_new: [u8; CRYPTO_KEY_LEN], frag_max: usize) -> Self {
        let mut claim_dev = od_crypto_rust::handshake::Sec2ClaimDevice::new(uid, 0, 120);
        claim_dev.set_claim_mode(true);
        Self {
            uid,
            state: od_proto::generated::wire_constants::OD_SEC2_STATE_UNCLAIMED,
            claim_dev,
            reasm: od_crypto_rust::handshake::Sec2Reassembler::new(),
            k_new,
            rx_queue: VecDeque::new(),
            frag_max,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl od_host::sec2_client::Sec2FrameLink for InMemorySec2ClaimLink {
    async fn send_frame(&mut self, frame: &[u8]) -> Result<(), String> {
        use od_crypto_rust::handshake::{encode_sec2_fragments, SEC2_MAX_BODY_LEN};
        use od_crypto_rust::sec2::ecdh::EphemeralKeyPair;
        use od_host::sec2_client::OsRandomSource;
        use od_proto::generated::wire_constants as wire;

        if frame == [0x00, wire::CMD_SEC_STATUS as u8] {
            let mut reply = vec![0u8; wire::OD_SEC2_STATUS_LEN as usize];
            reply[0] = wire::RESP_ACK as u8;
            reply[1] = wire::CMD_SEC_STATUS as u8;
            reply[2] = wire::OD_SEC2_VERSION as u8;
            reply[3] = self.state as u8;
            reply[4] = wire::OD_SEC2_SFLAG_CLAIM_MODE as u8;
            reply[7..15].copy_from_slice(&self.uid);
            self.rx_queue.push_back(reply);
            return Ok(());
        }
        let Some(msg) = self.reasm.push(frame).map_err(|e| format!("{e:?}"))? else {
            return Ok(());
        };
        let mut out_body = [0u8; SEC2_MAX_BODY_LEN];
        let sub_op = msg.sub_op;
        let len = match u32::from(sub_op) {
            wire::OD_SEC2_CLAIM_BEGIN => {
                let mut rng = OsRandomSource;
                let kp = EphemeralKeyPair::generate(&mut rng).unwrap();
                let qd = kp.public_xy();
                let nd = [0x5Au8; 16];
                self.claim_dev
                    .handle_begin(
                        msg.body,
                        qd,
                        nd,
                        self.k_new,
                        |peer| kp.agree(peer),
                        &mut out_body,
                    )
                    .map_err(|e| format!("{e:?}"))?
            }
            wire::OD_SEC2_CLAIM_NONCE => {
                let (n, _code) = self
                    .claim_dev
                    .handle_nonce::<()>(msg.body, &mut out_body)
                    .map_err(|e| format!("{e:?}"))?;
                n
            }
            wire::OD_SEC2_CLAIM_CONFIRM => {
                let (n, _outcome) = self
                    .claim_dev
                    .handle_confirm::<()>(msg.body, &mut out_body)
                    .map_err(|e| format!("{e:?}"))?;
                self.state = wire::OD_SEC2_STATE_CLAIMED;
                n
            }
            _ => return Err("unexpected sub_op".to_owned()),
        };
        let mut frags = Vec::new();
        encode_sec2_fragments(
            wire::CMD_SEC_CLAIM as u8,
            sub_op,
            &out_body[..len],
            self.frag_max,
            |f| {
                frags.push(f.to_vec());
                Ok::<(), ()>(())
            },
        )
        .unwrap();
        self.rx_queue.extend(frags);
        Ok(())
    }

    async fn recv_frame(&mut self) -> Result<Vec<u8>, String> {
        self.rx_queue
            .pop_front()
            .ok_or_else(|| "no reply frame queued".to_owned())
    }
}

#[test]
fn transportless_fleet_claim_device_sec2_refuses_to_mint_fake_local_key() {
    let _guard = vault_test_lock();
    let store_path = unique_test_store_path("refuse_fake_local_key");
    let _ = fleet_vault_init(store_path).unwrap();

    let err = fleet_claim_device_sec2(
        "ble:AA:BB:CC:DD:EE:00".to_owned(),
        Some("Fake Tag".to_owned()),
        Some("3.0.4".to_owned()),
        "ble".to_owned(),
        None,
        None,
        1_000,
    )
    .unwrap_err();
    assert!(err.contains("active BLE or LAN transport"));
    assert!(fleet_device_vault_summary("aa:bb:cc:dd:ee:00".to_owned())
        .unwrap()
        .is_none());
}

#[test]
fn claim_fail_closed_rotate_unclaim_and_explicit_forget_local_key() {
    let _guard = vault_test_lock();
    let store_path = unique_test_store_path("claim_fail_closed_and_forget");
    let init = fleet_vault_init(store_path).unwrap();
    assert!(init.vault_initialized);

    let dev_key = "ble:AA:BB:CC:DD:EE:01".to_owned();
    let device_key_bytes = [
        0x10, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32,
        0x10,
    ];
    let mut link = InMemorySec2ClaimLink::new_unclaimed([0x11; 8], device_key_bytes, 20);
    let claimed = futures::executor::block_on(claim_device_sec2_over_link(
        dev_key.clone(),
        Some("Living Room Desk".to_owned()),
        Some("3.0.4".to_owned()),
        "ble".to_owned(),
        Some(300_000),
        None,
        1_000,
        20,
        &mut link,
    ))
    .unwrap();
    assert_eq!(claimed.outcome, "claimed");
    assert_eq!(claimed.claim_state, "claimed");
    assert_eq!(claimed.hardware_key, "aa:bb:cc:dd:ee:01");
    assert_eq!(claimed.key_slot, Some(0));
    assert_eq!(claimed.key_generation, Some(1));
    let summary = claimed.summary.expect("claimed summary");
    assert_eq!(summary.display_name.as_deref(), Some("Living Room Desk"));
    assert!(summary.compatibility.fw3_sec2_capable);
    assert_eq!(summary.key_slots.len(), 1);
    assert_eq!(summary.key_slots[0].kind, "sec2_master");
    assert_eq!(summary.key_slots[0].generation, 1);

    // Persisted key MUST match the actual device-committed k_new, not a local random key.
    let exported_key = fleet_export_device_key_hex(dev_key.clone(), 0).unwrap();
    assert_eq!(exported_key, "1023456789abcdeffedcba9876543210");

    // Transport-less rotate and unclaim MUST fail closed without mutating SQLite!
    let rotate_err = fleet_rotate_device_key(dev_key.clone(), 0, 2_000).unwrap_err();
    assert!(rotate_err.contains("active authenticated BLE or LAN transport"));
    let unclaim_err = fleet_unclaim_device(dev_key.clone(), 2_500).unwrap_err();
    assert!(unclaim_err.contains("active authenticated BLE or LAN transport"));
    assert!(unclaim_err.contains("fleet_forget_local_key"));

    // Verify vault state & key were NOT mutated by failed rotate/unclaim.
    assert_eq!(
        fleet_export_device_key_hex(dev_key.clone(), 0).unwrap(),
        "1023456789abcdeffedcba9876543210"
    );
    let still_claimed = fleet_device_vault_summary(dev_key.clone())
        .unwrap()
        .unwrap();
    assert_eq!(still_claimed.claim_state, "claimed");
    assert_eq!(still_claimed.key_slots[0].generation, 1);

    // Redacted JSON export must never contain key bytes or key material fields.
    let exported = fleet_export_redacted_vault_json().unwrap();
    assert!(exported.contains("aa:bb:cc:dd:ee:01"));
    assert!(!exported.contains("1023456789abcdef"));
    assert!(!exported.contains("wrapped_key"));
    assert!(!exported.contains("key_bytes"));
    assert!(!exported.contains("secret"));

    // Explicit local-only credential removal drops keys while preserving identity + alias.
    let forgotten = fleet_forget_local_key(dev_key.clone(), 3_000).unwrap();
    assert_eq!(forgotten.outcome, "local_key_forgotten");
    assert_eq!(forgotten.claim_state, "unclaimed");
    let unc_summary = forgotten.summary.expect("unclaimed summary");
    assert_eq!(unc_summary.hardware_key, "aa:bb:cc:dd:ee:01");
    assert_eq!(
        unc_summary.display_name.as_deref(),
        Some("Living Room Desk")
    );
    assert!(unc_summary.key_slots.is_empty());
    assert!(!unc_summary.aliases.is_empty());
}

#[test]
fn claim_cancellation_preserves_identity_and_leaves_unclaimed() {
    let _guard = vault_test_lock();
    let store_path = unique_test_store_path("claim_cancel");
    let _ = fleet_vault_init(store_path).unwrap();

    let job_id = crate::api::allocate_job_id();
    let _ = crate::api::cancel_upload(job_id);

    let mut link = InMemorySec2ClaimLink::new_unclaimed([0x22; 8], [0xAA; 16], 20);
    let res = futures::executor::block_on(claim_device_sec2_over_link(
        "ble:AA:BB:CC:DD:EE:02".to_owned(),
        Some("Kitchen Fridge".to_owned()),
        Some("3.0.2".to_owned()),
        "ble".to_owned(),
        None,
        Some(job_id),
        10_000,
        20,
        &mut link,
    ))
    .unwrap();
    crate::api::release_job_id(job_id);

    assert_eq!(res.outcome, "cancelled");
    assert_eq!(res.claim_state, "unclaimed");
    assert_eq!(res.hardware_key, "aa:bb:cc:dd:ee:02");
    let summary = res.summary.expect("summary preserved on cancel");
    assert_eq!(summary.display_name.as_deref(), Some("Kitchen Fridge"));
    assert!(summary.key_slots.is_empty());
    assert_eq!(summary.aliases.len(), 1);
}

#[test]
fn locked_device_rejects_claim_and_remains_identifiable() {
    let _guard = vault_test_lock();
    let store_path = unique_test_store_path("claim_locked");
    let _ = fleet_vault_init(store_path).unwrap();

    let locked = fleet_mark_device_locked(
        "lan:AA:BB:CC:DD:EE:03".to_owned(),
        Some("Entryway Key Tag".to_owned()),
        Some("3.0.1".to_owned()),
        "lan".to_owned(),
        20_000,
    )
    .unwrap();
    assert_eq!(locked.outcome, "locked");
    assert_eq!(locked.claim_state, "locked");

    // Reconnect over BLE alias -> still identifies the same locked device and rejects claim.
    let mut link = InMemorySec2ClaimLink::new_unclaimed([0x33; 8], [0xBB; 16], 20);
    let rejected = futures::executor::block_on(claim_device_sec2_over_link(
        "ble:aa:bb:cc:dd:ee:03".to_owned(),
        None,
        None,
        "ble".to_owned(),
        None,
        None,
        21_000,
        20,
        &mut link,
    ))
    .unwrap();
    assert_eq!(rejected.outcome, "rejected");
    assert_eq!(rejected.claim_state, "locked");
    assert_eq!(rejected.hardware_key, "aa:bb:cc:dd:ee:03");
    let summary = rejected.summary.expect("summary preserved on reject");
    assert_eq!(summary.display_name.as_deref(), Some("Entryway Key Tag"));
    assert!(summary.aliases.len() >= 2);
}

#[test]
fn telemetry_history_bounds_ring_buffer_and_canonicalizes_routes() {
    let _guard = vault_test_lock();
    let key_ble = "ble:11:22:33:44:55:66".to_owned();
    let key_lan = "lan:11:22:33:44:55:66".to_owned();

    for i in 0..(MAX_TELEMETRY_SAMPLES_PER_DEVICE + 10) {
        let route = if i % 2 == 0 { "ble" } else { "lan" };
        let key = if i % 2 == 0 { &key_ble } else { &key_lan };
        let _ = fleet_record_telemetry(
            key.clone(),
            1_000 + (i as u64) * 60_000,
            Some(3900 + (i as u16 % 200)),
            1, // LiIon
            Some(22 + (i as i8 % 5)),
            Some(-62),
            route.to_owned(),
        );
    }

    let snap = fleet_telemetry_snapshot(key_lan);
    assert_eq!(snap.hardware_key, "11:22:33:44:55:66");
    assert_eq!(snap.sample_count as usize, MAX_TELEMETRY_SAMPLES_PER_DEVICE);
    assert_eq!(snap.samples.len(), MAX_TELEMETRY_SAMPLES_PER_DEVICE);
    assert!(snap.latest_battery_percent.is_some());
    assert_eq!(
        snap.samples.first().unwrap().timestamp_ms,
        1_000 + 10 * 60_000
    );
}

#[test]
fn od185_telemetry_uses_probed_capacity_estimator_and_lan_discovery_feeds_telemetry() {
    let _guard = vault_test_lock();
    let key = "lan:aa:bb:cc:dd:18:85";
    let target = crate::cache::PhysicalTargetId::canonicalize(&crate::cache::RouteAlias::new(key));
    {
        let mut cache = crate::cache::device_cache().lock().unwrap();
        cache.seed_config_for_test(
            &target,
            crate::ble::ProbedDisplayConfig {
                device_key: key.to_owned(),
                config_read_ok: true,
                panel_width: 296,
                panel_height: 128,
                color_scheme_wire: 0,
                has_calibration: false,
                drive_modes: Vec::new(),
                friendly_name: Some("CoinCellTag".to_owned()),
                model_name: None,
                manufacturer_name: None,
                device_location: None,
                active_width_mm: 0,
                active_height_mm: 0,
                screen_diagonal_tenths_inch: 0,
                display_count: 1,
                capacity_estimator_wire: Some(4), // LithiumPrimary (CR2450: 3000mV == 100%)
                power_mode_wire: Some(1),
            },
        );
    }

    // LAN/Thread discovery record at 3000mV must compute 100% using LithiumPrimary (not 0% LiIon).
    let tag = crate::lan::LanDiscoveredTag {
        device_key: key.to_owned(),
        instance_name: "OD-185".to_owned(),
        host: "fd00::1".to_owned(),
        port: 2446,
        mac: "AA:BB:CC:DD:18:85".to_owned(),
        tls: false,
        has_msd: true,
        battery_mv: Some(3000),
        temperature_c: Some(21),
        link_class: Some("thread".to_owned()),
    };
    record_telemetry_from_lan_discovery(&tag);

    let snap = fleet_telemetry_snapshot(key.to_owned());
    assert_eq!(snap.latest_battery_mv, Some(3000));
    assert_eq!(
        snap.latest_battery_percent,
        Some(100),
        "3000 mV on LithiumPrimary (wire 4) must be 100%, not LiIon 0%"
    );
    assert_eq!(snap.latest_temperature_c, Some(21));
    assert_eq!(
        snap.samples.last().map(|s| s.route_kind.as_str()),
        Some("thread")
    );
}

#[test]
fn import_export_device_key_hex_roundtrips_and_keeps_summary_redacted() {
    let _guard = vault_test_lock();
    let store_path = unique_test_store_path("import_export_hex");
    let _ = fleet_vault_init(store_path).unwrap();

    let raw_hex = "0123456789abcdef0011223344556677";
    let formatted_hex = " 0x01:23:45:67:89:AB:CD:EF 0011223344556677 ";

    let summary = fleet_import_device_key_hex(
        "ble:AA:BB:CC:DD:EE:99".to_owned(),
        0,
        formatted_hex.to_owned(),
        Some("HA Imported Tag".to_owned()),
    )
    .unwrap();
    assert_eq!(summary.hardware_key, "aa:bb:cc:dd:ee:99");
    assert_eq!(summary.display_name.as_deref(), Some("HA Imported Tag"));
    assert_eq!(summary.claim_state, "claimed");
    assert_eq!(summary.auth_protocol, "sec2_ecdh");
    assert_eq!(summary.key_slots.len(), 1);
    assert_eq!(summary.key_slots[0].slot, 0);
    assert_eq!(summary.key_slots[0].kind, "sec2_master");

    let debug_str = format!("{summary:?}").to_ascii_lowercase();
    assert!(!debug_str.contains(raw_hex));
    assert!(!debug_str.contains("0123456789abcdef"));
    let redacted_json = fleet_export_redacted_vault_json()
        .unwrap()
        .to_ascii_lowercase();
    assert!(!redacted_json.contains(raw_hex));
    assert!(!redacted_json.contains("0123456789abcdef"));

    let exported = fleet_export_device_key_hex("aa:bb:cc:dd:ee:99".to_owned(), 0).unwrap();
    assert_eq!(exported, raw_hex);

    let backup_hex = "fedcba9876543210ffeeddccbbaa9988";
    let backup_summary = fleet_import_device_key_hex(
        "aa:bb:cc:dd:ee:99".to_owned(),
        2,
        backup_hex.to_owned(),
        None,
    )
    .unwrap();
    assert_eq!(
        backup_summary.display_name.as_deref(),
        Some("HA Imported Tag")
    );
    assert_eq!(backup_summary.key_slots.len(), 2);
    let exported_backup =
        fleet_export_device_key_hex("lan:AA:BB:CC:DD:EE:99".to_owned(), 2).unwrap();
    assert_eq!(exported_backup, backup_hex);
}

#[test]
fn import_export_device_key_hex_rejects_invalid_inputs() {
    let _guard = vault_test_lock();
    let store_path = unique_test_store_path("import_export_invalid");
    let _ = fleet_vault_init(store_path).unwrap();

    assert!(fleet_import_device_key_hex(
        "   ".to_owned(),
        0,
        "0123456789abcdef0011223344556677".to_owned(),
        None,
    )
    .is_err());
    assert!(fleet_export_device_key_hex("".to_owned(), 0).is_err());

    let short_err = fleet_import_device_key_hex(
        "aa:bb:cc:dd:ee:88".to_owned(),
        0,
        "0123456789abcdef".to_owned(),
        None,
    )
    .unwrap_err();
    assert!(short_err.contains("32 hex characters"));

    let long_err = fleet_import_device_key_hex(
        "aa:bb:cc:dd:ee:88".to_owned(),
        0,
        "0123456789abcdef001122334455667700".to_owned(),
        None,
    )
    .unwrap_err();
    assert!(long_err.contains("32 hex characters"));

    let bad_hex = fleet_import_device_key_hex(
        "aa:bb:cc:dd:ee:88".to_owned(),
        0,
        "0123456789abcdef00112233445566zz".to_owned(),
        None,
    )
    .unwrap_err();
    assert!(bad_hex.contains("Invalid hex character"));

    let missing = fleet_export_device_key_hex("aa:bb:cc:dd:ee:88".to_owned(), 0).unwrap_err();
    assert!(missing.contains("No key stored"));
}

#[test]
fn import_device_key_accepts_opendisplay_landing_url_and_base64_and_rejects_zero_key() {
    let _guard = vault_test_lock();
    let store_path = unique_test_store_path("import_url_b64");
    let _ = fleet_vault_init(store_path).unwrap();

    let summary = fleet_import_device_key_hex(
        "16:63:93:F6:8F:A5".to_owned(),
        0,
        "https://opendisplay.org/l/?AAD2j6UQI0VniavN7_7cuph2VDIQAAA".to_owned(),
        Some("OD-X4".to_owned()),
    )
    .unwrap();
    assert_eq!(summary.hardware_key, "16:63:93:f6:8f:a5");
    assert_eq!(summary.claim_state, "claimed");
    let exported = fleet_export_device_key_hex("16:63:93:F6:8F:A5".to_owned(), 0).unwrap();
    assert_eq!(exported, "1023456789abcdeffedcba9876543210");

    let _ = fleet_import_device_key_hex(
        "aa:bb:cc:dd:ee:71".to_owned(),
        0,
        "ASNFZ4mrze8AESIzRFVmdw==".to_owned(),
        None,
    )
    .unwrap();
    assert_eq!(
        fleet_export_device_key_hex("aa:bb:cc:dd:ee:71".to_owned(), 0).unwrap(),
        "0123456789abcdef0011223344556677"
    );

    let _ = fleet_import_device_key_hex(
        "aa:bb:cc:dd:ee:72".to_owned(),
        0,
        "ECNFZ4mrze_-3LqYdlQyEA".to_owned(),
        None,
    )
    .unwrap();
    assert_eq!(
        fleet_export_device_key_hex("aa:bb:cc:dd:ee:72".to_owned(), 0).unwrap(),
        "1023456789abcdeffedcba9876543210"
    );

    let mut zero_url_buf = [0u8; 96];
    let zero_url = od_device::boot_screen::format_boot_qr_url(
        [0x16, 0x63, 0x93, 0xF6, 0x8F, 0xA5],
        0,
        0,
        None,
        &mut zero_url_buf,
    );
    let zero_err =
        fleet_import_device_key_hex("aa:bb:cc:dd:ee:73".to_owned(), 0, zero_url.to_owned(), None)
            .unwrap_err();
    assert!(
        zero_err.contains("all-zero"),
        "expected all-zero key rejection, got: {zero_err}"
    );

    let setup_err = fleet_import_device_key_hex(
        "aa:bb:cc:dd:ee:74".to_owned(),
        0,
        "https://opendisplay.org/l/?f=1&k=1&i=1A2B3C&t=3&v=3.0.0".to_owned(),
        None,
    )
    .unwrap_err();
    assert!(
        setup_err.contains("Setup URL"),
        "expected Setup URL rejection, got: {setup_err}"
    );
}
