//! Bounded per-device telemetry ring buffer fed by BLE advertisements and
//! LAN/Thread discovery & probe events, using probed battery chemistry
//! (`OD-50` / `OD-185`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use od_host::coordinator::types::DeviceSnapshot;

use crate::ble::DiscoveredDisplay;
use crate::lan::LanDiscoveredTag;

use super::{canonical_hardware_key, DeviceTelemetrySnapshot, TelemetrySample};

/// Maximum telemetry samples retained per canonical device in memory.
pub const MAX_TELEMETRY_SAMPLES_PER_DEVICE: usize = 48;

#[derive(Default)]
struct TelemetryStore {
    by_device: BTreeMap<String, VecDeque<TelemetrySample>>,
}

fn telemetry_store() -> &'static Mutex<TelemetryStore> {
    static STORE: OnceLock<Mutex<TelemetryStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(TelemetryStore::default()))
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Resolves the device's probed/cached `PowerOption.capacity_estimator` wire
/// value (`1..=5`), defaulting to `0` (`LiIon`) only when unknown (`OD-185`).
pub(crate) fn resolve_device_capacity_estimator(device_key: &str) -> u8 {
    crate::ble::ble_get_cached_tag_config(device_key.to_owned())
        .and_then(|cfg| cfg.capacity_estimator_wire)
        .unwrap_or(0)
}

/// Records a telemetry observation for `device_key` into the bounded per-device
/// ring buffer and returns the updated [`DeviceTelemetrySnapshot`].
pub fn fleet_record_telemetry(
    device_key: String,
    timestamp_ms: u64,
    battery_mv: Option<u16>,
    capacity_estimator_wire: u8,
    temperature_c: Option<i8>,
    rssi: Option<i16>,
    route_kind: String,
) -> DeviceTelemetrySnapshot {
    let hw = canonical_hardware_key(&device_key);
    let effective_estimator = if capacity_estimator_wire == 0 {
        resolve_device_capacity_estimator(&device_key)
    } else {
        capacity_estimator_wire
    };
    let battery_percent = battery_mv
        .filter(|&mv| mv > 0)
        .map(|mv| od_proto::battery::battery_soc_percent_or_default(effective_estimator, mv));
    let sample = TelemetrySample {
        timestamp_ms,
        battery_mv,
        battery_percent,
        temperature_c,
        rssi,
        route_kind: if route_kind.trim().is_empty() {
            "ble".to_owned()
        } else {
            route_kind.trim().to_ascii_lowercase()
        },
    };

    let mut store = telemetry_store().lock().unwrap_or_else(|e| e.into_inner());
    let ring = store.by_device.entry(hw.clone()).or_default();
    if ring.len() >= MAX_TELEMETRY_SAMPLES_PER_DEVICE {
        ring.pop_front();
    }
    ring.push_back(sample);
    snapshot_from_ring(&hw, ring)
}

/// Records telemetry automatically from an accepted BLE advertisement using the
/// device's probed/cached `capacity_estimator` (`OD-185`).
pub(crate) fn record_telemetry_from_adv(tag: &DiscoveredDisplay) {
    if tag.battery_mv.is_none() && tag.temperature_c.is_none() && tag.rssi.is_none() {
        return;
    }
    let estimator = resolve_device_capacity_estimator(&tag.device_key);
    let _ = fleet_record_telemetry(
        tag.device_key.clone(),
        now_epoch_ms(),
        tag.battery_mv,
        estimator,
        tag.temperature_c,
        tag.rssi,
        "ble".to_owned(),
    );
}

fn classify_lan_route_kind(
    link_class: Option<&str>,
    host: &str,
    supports_or_uses_udp: bool,
) -> &'static str {
    if let Some(cls) = link_class {
        let lower = cls.trim().to_ascii_lowercase();
        if lower == "thread" {
            return "thread";
        }
        if lower == "wifi" {
            return "wifi";
        }
    }
    if supports_or_uses_udp {
        return "thread";
    }
    let lower_host = host.trim().to_ascii_lowercase();
    let unbracketed = lower_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&lower_host);
    if unbracketed.starts_with("fd")
        || unbracketed.starts_with("fc")
        || unbracketed.starts_with("od-")
    {
        "thread"
    } else {
        "lan"
    }
}

/// Records battery and route telemetry from a LAN/Thread mDNS discovery record (`OD-50`).
pub(crate) fn record_telemetry_from_lan_discovery(tag: &LanDiscoveredTag) {
    let route_kind =
        classify_lan_route_kind(tag.link_class.as_deref(), &tag.host, tag.supports_udp);
    let estimator = resolve_device_capacity_estimator(&tag.device_key);
    let _ = fleet_record_telemetry(
        tag.device_key.clone(),
        now_epoch_ms(),
        tag.battery_mv,
        estimator,
        tag.temperature_c,
        None,
        route_kind.to_owned(),
    );
}

/// Records battery and route telemetry from a completed LAN/Thread probe (`OD-50` / `OD-185`).
pub(crate) fn record_telemetry_from_lan_probe(
    device_key: &str,
    host: &str,
    use_udp: bool,
    snap: &DeviceSnapshot,
) {
    let route_kind = classify_lan_route_kind(None, host, use_udp);
    let estimator = snap
        .config_metadata
        .as_ref()
        .and_then(|m| m.capacity_estimator_wire)
        .unwrap_or_else(|| resolve_device_capacity_estimator(device_key));
    let (battery_mv, temperature_c) = match snap.last_msd.as_ref() {
        Some(msd) => {
            let temp_c =
                (msd.temperature_half_c / 2).clamp(i16::from(i8::MIN), i16::from(i8::MAX)) as i8;
            (Some(msd.battery_mv), Some(temp_c))
        }
        None => (None, None),
    };
    let _ = fleet_record_telemetry(
        device_key.to_owned(),
        now_epoch_ms(),
        battery_mv,
        estimator,
        temperature_c,
        None,
        route_kind.to_owned(),
    );
}

/// Returns the bounded telemetry history snapshot for a single device.
pub fn fleet_telemetry_snapshot(device_key: String) -> DeviceTelemetrySnapshot {
    let hw = canonical_hardware_key(&device_key);
    let store = telemetry_store().lock().unwrap_or_else(|e| e.into_inner());
    match store.by_device.get(&hw) {
        Some(ring) => snapshot_from_ring(&hw, ring),
        None => DeviceTelemetrySnapshot {
            hardware_key: hw,
            latest_timestamp_ms: None,
            latest_battery_mv: None,
            latest_battery_percent: None,
            latest_temperature_c: None,
            latest_rssi: None,
            sample_count: 0,
            samples: Vec::new(),
        },
    }
}

/// Returns telemetry history snapshots for all devices observed in this process.
pub fn fleet_telemetry_snapshots() -> Vec<DeviceTelemetrySnapshot> {
    let store = telemetry_store().lock().unwrap_or_else(|e| e.into_inner());
    store
        .by_device
        .iter()
        .map(|(hw, ring)| snapshot_from_ring(hw, ring))
        .collect()
}

fn snapshot_from_ring(hw: &str, ring: &VecDeque<TelemetrySample>) -> DeviceTelemetrySnapshot {
    let latest = ring.back();
    DeviceTelemetrySnapshot {
        hardware_key: hw.to_owned(),
        latest_timestamp_ms: latest.map(|s| s.timestamp_ms),
        latest_battery_mv: latest.and_then(|s| s.battery_mv),
        latest_battery_percent: latest.and_then(|s| s.battery_percent),
        latest_temperature_c: latest.and_then(|s| s.temperature_c),
        latest_rssi: latest.and_then(|s| s.rssi),
        sample_count: ring.len() as u32,
        samples: ring.iter().cloned().collect(),
    }
}
