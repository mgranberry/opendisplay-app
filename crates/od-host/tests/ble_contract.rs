use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use od_host::ble::{
    discover_opendisplay_characteristic, normalize_ble_advertisement, BleAdapterSession,
    BleAdvertisementInput, BleCharacteristicCandidate, BleCharacteristicProps, BleConnectionId,
    BleContractError, BleDeviceKey, BleFaultScript, BleManufacturerPayload, BleMtuLimits,
    BleScanTracker, BleSessionEvent, BleSessionPhase, BleWriteMode, BleWriteToken,
    ScriptedBleTransport, BLE_CONSERVATIVE_FALLBACK_VALUE_LEN, BLE_MAX_RX_QUEUE,
    OPENDISPLAY_CHAR_UUID_16, OPENDISPLAY_SERVICE_UUID_16,
};
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{CallerId, CoordinatorConfig, RouteCapabilities, RouteKind};
use od_host::coordinator::Coordinator;
use od_host::scripted::{load_named_fixture, DeterministicClock};
use od_host::update::{Display, UpdateError, UpdateKind};
use od_proto::direct::TransferCapabilities;
use od_proto::identity::MANUFACTURER_ID;

fn sample_v1_msd_payload() -> [u8; 14] {
    [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x50, 0x80, 0x10,
    ]
}

fn drive_ble<F: Future>(drv: impl Future, clock: &DeterministicClock, cli: F) -> F::Output {
    let mut d = pin!(drv);
    let mut c = pin!(cli);
    let mut cx = Context::from_waker(Waker::noop());
    let mut done = false;
    for _ in 0..5_000 {
        if let Poll::Ready(out) = c.as_mut().poll(&mut cx) {
            return out;
        }
        if !done && d.as_mut().poll(&mut cx).is_ready() {
            done = true;
        }
        if let Poll::Ready(out) = c.as_mut().poll(&mut cx) {
            return out;
        }
        if !done {
            let _ = clock.advance_to_pending_deadline();
        } else {
            panic!("driver exited early");
        }
    }
    panic!("drive_ble exceeded poll limit");
}

#[test]
fn ble_advertisement_normalization_and_deduplication_never_merges_by_name() {
    let payload = sample_v1_msd_payload();
    let mut combined = vec![0x46, 0x24]; // 0x2446 LE
    combined.extend_from_slice(&payload);

    let mut tracker = BleScanTracker::default();
    let g1 = tracker.start_scan();

    // Advertisement WITHOUT service UUID, separated company ID 0x2446
    assert!(tracker
        .ingest(&BleAdvertisementInput {
            device_key: BleDeviceKey("ble-dev-a".into()),
            scan_generation: g1,
            local_name: Some("Tag".into()),
            service_uuids_16: &[],
            manufacturer_data: &[BleManufacturerPayload::Separated {
                company_id: MANUFACTURER_ID,
                payload: &payload,
            }],
            mac_hint: Some([0xAA, 0, 0, 0, 0, 1]),
            rssi: Some(-55),
        })
        .unwrap());

    // Distinct device with SAME local_name "Tag" and combined record -> stays distinct!
    assert!(tracker
        .ingest(&BleAdvertisementInput {
            device_key: BleDeviceKey("ble-dev-b".into()),
            scan_generation: g1,
            local_name: Some("Tag".into()),
            service_uuids_16: &[OPENDISPLAY_SERVICE_UUID_16],
            manufacturer_data: &[BleManufacturerPayload::CombinedRecord(&combined)],
            mac_hint: Some([0xAA, 0, 0, 0, 0, 2]),
            rssi: Some(-60),
        })
        .unwrap());

    assert_eq!(tracker.devices().count(), 2);

    // Malformed MSD with OpenDisplay service UUID surfaces error on normalized record
    let malformed = normalize_ble_advertisement(&BleAdvertisementInput {
        device_key: BleDeviceKey("ble-bad".into()),
        scan_generation: g1,
        local_name: None,
        service_uuids_16: &[OPENDISPLAY_SERVICE_UUID_16],
        manufacturer_data: &[BleManufacturerPayload::Separated {
            company_id: MANUFACTURER_ID,
            payload: &[0x01, 0x02],
        }],
        mac_hint: None,
        rssi: None,
    })
    .unwrap();
    assert!(malformed.msd_error.is_some());

    // Conflicting MSD records rejected
    let mut other_payload = payload;
    other_payload[11] = 0x55;
    assert_eq!(
        normalize_ble_advertisement(&BleAdvertisementInput {
            device_key: BleDeviceKey("ble-conflict".into()),
            scan_generation: g1,
            local_name: None,
            service_uuids_16: &[],
            manufacturer_data: &[
                BleManufacturerPayload::Separated {
                    company_id: MANUFACTURER_ID,
                    payload: &payload,
                },
                BleManufacturerPayload::Separated {
                    company_id: MANUFACTURER_ID,
                    payload: &other_payload,
                },
            ],
            mac_hint: None,
            rssi: None,
        }),
        Err(BleContractError::ConflictingMsd)
    );

    // Stale scan generation ignored
    let _g2 = tracker.start_scan();
    assert!(!tracker
        .ingest(&BleAdvertisementInput {
            device_key: BleDeviceKey("ble-dev-a".into()),
            scan_generation: g1,
            local_name: None,
            service_uuids_16: &[OPENDISPLAY_SERVICE_UUID_16],
            manufacturer_data: &[],
            mac_hint: None,
            rssi: None,
        })
        .unwrap());
}

#[test]
fn ble_mtu_limits_gatt_discovery_and_session_lifecycle() {
    // Unknown MTU falls back to 20 bytes
    let unknown = BleMtuLimits::from_att_mtu(None, None, None);
    assert_eq!(unknown.max_write_value, BLE_CONSERVATIVE_FALLBACK_VALUE_LEN);
    assert_eq!(
        unknown.max_write_nr_value,
        BLE_CONSERVATIVE_FALLBACK_VALUE_LEN
    );
    assert!(unknown
        .validate_frame(BleWriteMode::WithResponse, &[0u8; 20])
        .is_ok());
    assert!(matches!(
        unknown.validate_frame(BleWriteMode::WithResponse, &[0u8; 21]),
        Err(BleContractError::FrameTooLarge { len: 21, max: 20 })
    ));

    // Separate WRITE and WRITE_NR capacities, ATT overhead deducted once
    let asym = BleMtuLimits::from_att_mtu(Some(247), Some(244), Some(180));
    assert_eq!(asym.max_write_value, 244);
    assert_eq!(asym.max_write_nr_value, 180);

    // Discovery validation
    let ok_props = BleCharacteristicProps {
        write: true,
        write_without_response: true,
        notify: true,
    };
    assert_eq!(
        discover_opendisplay_characteristic(&[]),
        Err(BleContractError::MissingCharacteristic)
    );
    assert_eq!(
        discover_opendisplay_characteristic(&[
            BleCharacteristicCandidate {
                service_uuid_16: OPENDISPLAY_SERVICE_UUID_16,
                char_uuid_16: OPENDISPLAY_CHAR_UUID_16,
                props: ok_props,
            },
            BleCharacteristicCandidate {
                service_uuid_16: OPENDISPLAY_SERVICE_UUID_16,
                char_uuid_16: OPENDISPLAY_CHAR_UUID_16,
                props: ok_props,
            },
        ]),
        Err(BleContractError::AmbiguousCharacteristic)
    );
    let disc = discover_opendisplay_characteristic(&[BleCharacteristicCandidate {
        service_uuid_16: OPENDISPLAY_SERVICE_UUID_16,
        char_uuid_16: OPENDISPLAY_CHAR_UUID_16,
        props: ok_props,
    }])
    .unwrap();

    // Listener must be installed before subscribe
    let cid = BleConnectionId(7);
    let mut sess = BleAdapterSession::new(cid, disc, asym, false, 2);
    assert_eq!(
        sess.finish_subscribe(Ok(())),
        Err(BleContractError::ListenerNotInstalled)
    );
    sess.install_listener().unwrap();
    assert_eq!(sess.phase(), BleSessionPhase::ListenerInstalled);
    sess.finish_subscribe(Ok(())).unwrap();
    assert_eq!(sess.phase(), BleSessionPhase::Ready);

    // Notification before local write completion & backpressure
    let t1 = sess
        .begin_write(BleWriteMode::WithoutResponse, &[0, 0x81])
        .unwrap();
    let t2 = sess
        .begin_write(BleWriteMode::WithoutResponse, &[0, 0x81])
        .unwrap();
    assert_eq!(
        sess.begin_write(BleWriteMode::WithoutResponse, &[0, 0x81]),
        Err(BleContractError::Backpressure {
            in_flight: 2,
            max: 2
        })
    );
    assert!(sess.on_notification(cid, vec![0x00, 0x82]).unwrap());
    assert!(sess.on_write_completed(cid, t1).unwrap());
    assert!(sess.on_write_completed(cid, t2).unwrap());
    assert!(matches!(
        sess.pop_event(),
        Some(BleSessionEvent::Notification { .. })
    ));
    assert!(matches!(
        sess.pop_event(),
        Some(BleSessionEvent::WriteCompleted {
            mode: BleWriteMode::WithoutResponse,
            ..
        })
    ));
    assert!(matches!(
        sess.pop_event(),
        Some(BleSessionEvent::WriteCompleted {
            mode: BleWriteMode::WithoutResponse,
            ..
        })
    ));

    // Failed write releases in-flight slot without emitting WriteCompleted
    let t3 = sess
        .begin_write(BleWriteMode::WithResponse, &[0, 0x64])
        .unwrap();
    let t4 = sess
        .begin_write(BleWriteMode::WithResponse, &[0, 0x64])
        .unwrap();
    assert!(sess.on_write_failed(cid, t3));
    assert!(!sess.on_write_failed(BleConnectionId(999), t4));
    assert_eq!(sess.in_flight_count(), 1);
    let t5 = sess
        .begin_write(BleWriteMode::WithResponse, &[0, 0x64])
        .unwrap();
    assert!(sess.on_write_completed(cid, t4).unwrap());
    assert!(sess.on_write_completed(cid, t5).unwrap());
    assert!(matches!(
        sess.pop_event(),
        Some(BleSessionEvent::WriteCompleted { .. })
    ));
    assert!(matches!(
        sess.pop_event(),
        Some(BleSessionEvent::WriteCompleted { .. })
    ));
    assert!(sess.pop_event().is_none());

    // Stale connection callbacks ignored
    assert!(!sess
        .on_write_completed(BleConnectionId(99), BleWriteToken(1))
        .unwrap());
    assert!(!sess.on_notification(BleConnectionId(99), vec![0]).unwrap());

    // Receive overflow surfaces explicit error
    for _ in 0..BLE_MAX_RX_QUEUE {
        assert!(sess.on_notification(cid, vec![0]).unwrap());
    }
    assert_eq!(
        sess.on_notification(cid, vec![0]),
        Err(BleContractError::ReceiveOverflow)
    );

    // Retirement clears queued events and blocks new writes
    let _ = sess.retire("cancelled");
    assert_eq!(sess.phase(), BleSessionPhase::Retired);
    assert_eq!(
        sess.begin_write(BleWriteMode::WithResponse, &[0, 0x70]),
        Err(BleContractError::Retired)
    );
}

#[test]
fn ble_scripted_transport_traces_through_display_and_faults() {
    let mono_odd = load_named_fixture("mono_odd").unwrap();
    let caps = TransferCapabilities {
        supports_pipe: false,
        supports_compression: false,
        supports_partial: false,
        is_1bpp: true,
    };
    let limits = BleMtuLimits::from_att_mtu(Some(247), Some(244), Some(244));

    for fault in [
        BleFaultScript::None,
        BleFaultScript::NotifyBeforeWriteComplete,
    ] {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let dev = coord
            .ingest_discovery_at(
                0,
                DiscoveryObservation {
                    route_kind: RouteKind::Ble {
                        peripheral_id: "ble-01".into(),
                        address: None,
                    },
                    route_caps: RouteCapabilities {
                        max_payload: 244,
                        supports_encryption: true,
                        ..RouteCapabilities::default()
                    },
                    display_name: Some("BLE Tag".into()),
                    hardware_key: Some(HardwareKey::Serial("BLE-01".into())),
                    target_hint: None,
                    panel_hint: Some((9, 3)),
                    payload: DiscoveryPayload::None,
                },
            )
            .unwrap();
        coord.set_transfer_capabilities(dev, caps);
        let clock = DeterministicClock::new();
        let transport = ScriptedBleTransport::new(9, 3, 6, caps, limits, fault);
        let (display, driver) = Display::new(
            dev,
            CallerId::new("ble-test"),
            coord,
            FakeAuthenticator::always_succeed(None),
            transport.clone(),
            clock.clone(),
        );
        let out = drive_ble(
            driver.run(),
            &clock,
            display.update(UpdateKind::Full, &mono_odd),
        )
        .unwrap();
        assert_eq!(out.confirmed_kind, UpdateKind::Full);
        assert_eq!(
            transport.delivered_bytes(),
            vec![0x55, 0x00, 0xff, 0x80, 0x55, 0x00]
        );
    }

    // Disconnect mid-write surfaces error cleanly
    let mut coord2 = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let dev2 = coord2
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Ble {
                    peripheral_id: "ble-02".into(),
                    address: None,
                },
                route_caps: RouteCapabilities {
                    max_payload: 244,
                    supports_encryption: true,
                    ..RouteCapabilities::default()
                },
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("BLE-02".into())),
                target_hint: None,
                panel_hint: Some((9, 3)),
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    coord2.set_transfer_capabilities(dev2, caps);
    let clock2 = DeterministicClock::new();
    let transport2 =
        ScriptedBleTransport::new(9, 3, 6, caps, limits, BleFaultScript::DisconnectOnWrite(2));
    let (d2, drv2) = Display::new(
        dev2,
        CallerId::new("ble-disc"),
        coord2,
        FakeAuthenticator::always_succeed(None),
        transport2,
        clock2.clone(),
    );
    let err = drive_ble(drv2.run(), &clock2, d2.update(UpdateKind::Full, &mono_odd)).unwrap_err();
    assert!(matches!(
        err,
        UpdateError::Transport(_) | UpdateError::UncertainOutcome(_)
    ));
}
