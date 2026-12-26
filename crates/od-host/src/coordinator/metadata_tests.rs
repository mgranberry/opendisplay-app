#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::parse_config_device_metadata;
use od_proto::config::FlexBuilder;
use od_proto::generated::tlv_schema::{
    DataExtended, DisplayConfig, ManufacturerData, PowerOption, SystemConfig,
};

#[test]
fn parse_config_device_metadata_extracts_names_mfr_diagonal_and_display_count() {
    let mut buf = [0u8; 512];
    let mut builder = FlexBuilder::new(&mut buf).expect("builder");
    builder.push(&SystemConfig::zeroed()).expect("system");

    let mut mfr = ManufacturerData::zeroed();
    mfr.set_manufacturer_id(2); // Waveshare
    builder.push(&mfr).expect("mfr");

    let mut disp0 = DisplayConfig::zeroed();
    disp0.set_instance_number(0);
    disp0.set_active_width_mm(163);
    disp0.set_active_height_mm(98);
    builder.push(&disp0).expect("disp0");

    let mut disp1 = DisplayConfig::zeroed();
    disp1.set_instance_number(1);
    builder.push(&disp1).expect("disp1");

    let mut ext = DataExtended::zeroed();
    let mut friendly = [0u8; 32];
    friendly[..10].copy_from_slice(b"LivingTag\0");
    ext.set_friendly_name(&friendly);
    let mut loc = [0u8; 32];
    loc[..4].copy_from_slice(b"Desk");
    ext.set_device_location(&loc);
    builder.push(&ext).expect("ext");

    let mut power = PowerOption::zeroed();
    power.set_power_mode(1); // Battery
    power.set_capacity_estimator(4); // LithiumPrimary
    builder.push(&power).expect("power");

    let raw = builder.finish().expect("finish");
    let meta = parse_config_device_metadata(raw).expect("metadata");
    assert_eq!(meta.friendly_name.as_deref(), Some("LivingTag"));
    assert_eq!(meta.device_location.as_deref(), Some("Desk"));
    assert_eq!(meta.manufacturer_name.as_deref(), Some("Waveshare"));
    assert_eq!(meta.model_name, None);
    assert_eq!(meta.active_width_mm, 163);
    assert_eq!(meta.active_height_mm, 98);
    assert_eq!(meta.screen_diagonal_tenths_inch, 75);
    assert_eq!(meta.display_count, 2);
    assert_eq!(meta.power_mode_wire, Some(1));
    assert_eq!(meta.capacity_estimator_wire, Some(4));
}

#[test]
fn seed_cached_snapshot_populates_capabilities_without_probe() {
    use super::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
    use super::ports::MemoryStorage;
    use super::types::{
        ConnectionStateSnapshot, CoordinatorConfig, DeviceSnapshot, RouteCapabilities, RouteKind,
    };
    use super::Coordinator;
    use od_proto::direct::TransferCapabilities;
    use od_proto::drive_modes::PartialState;

    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let dev = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Ble {
                    peripheral_id: "AA:BB:CC:DD:EE:01".to_owned(),
                    address: None,
                },
                route_caps: RouteCapabilities::default(),
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("AA:BB:CC:DD:EE:01".to_owned())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .expect("discovery");

    let cached = DeviceSnapshot {
        device_id: dev,
        display_name: Some("DeskTag".to_owned()),
        target: None,
        panel: Some((800, 480)),
        last_msd: None,
        connection: ConnectionStateSnapshot::Disconnected,
        routes: Vec::new(),
        transfer_capabilities: TransferCapabilities {
            supports_pipe: true,
            supports_compression: true,
            supports_partial: true,
            is_1bpp: true,
        },
        drive_capabilities: None,
        drive_modes: Vec::new(),
        calibrations: Vec::new(),
        gray4_code_map: Some([0, 1, 2, 3]),
        config_metadata: None,
        partial_state: PartialState::default(),
        needs_reconciliation: false,
        needs_display_baseline: false,
        provisional_conflicts: Vec::new(),
        active_job: None,
        queued_jobs: 0,
    };

    coord.seed_cached_snapshot(dev, &cached);
    let snap = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == dev)
        .expect("device snapshot");
    assert_eq!(snap.display_name.as_deref(), Some("DeskTag"));
    assert_eq!(snap.panel, Some((800, 480)));
    assert!(snap.transfer_capabilities.supports_partial);
    assert!(snap.transfer_capabilities.is_1bpp);
    assert_eq!(snap.gray4_code_map, Some([0, 1, 2, 3]));
}
