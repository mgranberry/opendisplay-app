//! Persistent, bounded per-device telemetry history fed by BLE advertisements
//! and LAN/Thread discovery & probe events, using probed battery chemistry
//! (`OD-50` / `OD-185`) and backed by SQLite `telemetry_samples`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use od_host::coordinator::types::DeviceSnapshot;

use crate::ble::DiscoveredDisplay;
use crate::lan::LanDiscoveredTag;

use super::{canonical_hardware_key, DeviceTelemetrySnapshot, TelemetrySample};

/// Maximum telemetry samples retained per canonical device in memory and SQLite.
pub const MAX_TELEMETRY_SAMPLES_PER_DEVICE: usize = 500;

/// Minimum interval between disk writes when observed telemetry values are unchanged.
pub const TELEMETRY_DISK_THROTTLE_MS: u64 = 60_000;

#[derive(Clone, Debug, Eq, PartialEq)]
struct PersistedTelemetryKey {
    observed_at_ms: u64,
    battery_mv: Option<u16>,
    battery_pct: Option<u8>,
    temperature_c: Option<i8>,
    rssi: Option<i16>,
    route_kind: String,
    capacity_estimator_wire: u8,
}

impl PersistedTelemetryKey {
    fn from_sample(sample: &TelemetrySample, capacity_estimator_wire: u8) -> Self {
        Self {
            observed_at_ms: sample.timestamp_ms,
            battery_mv: sample.battery_mv,
            battery_pct: sample.battery_percent,
            temperature_c: sample.temperature_c,
            rssi: sample.rssi,
            route_kind: sample.route_kind.clone(),
            capacity_estimator_wire,
        }
    }

    fn values_differ(&self, other: &Self) -> bool {
        (
            self.battery_mv,
            self.battery_pct,
            self.temperature_c,
            self.rssi,
            &self.route_kind,
            self.capacity_estimator_wire,
        ) != (
            other.battery_mv,
            other.battery_pct,
            other.temperature_c,
            other.rssi,
            &other.route_kind,
            other.capacity_estimator_wire,
        )
    }
}

#[derive(Default)]
struct TelemetryStore {
    by_device: BTreeMap<String, VecDeque<TelemetrySample>>,
    last_persisted: BTreeMap<String, PersistedTelemetryKey>,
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

/// Reloads persisted telemetry history from SQLite `telemetry_samples` into
/// `TelemetryStore` when the vault directory is initialized or switched.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn reload_telemetry_from_db() {
    let loaded = crate::studio_db::with_studio_db(|conn, _dir| {
        let mut stmt = conn
            .prepare(
                "SELECT device_key, observed_at_ms, battery_mv, battery_pct,
                        temperature_c, rssi, route_kind, capacity_estimator_wire
                 FROM telemetry_samples
                 ORDER BY observed_at_ms ASC, id ASC",
            )
            .map_err(|e| format!("failed to query telemetry_samples: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                let device_key: String = r.get(0)?;
                let observed_at_ms = r.get::<_, i64>(1)?.max(0) as u64;
                let battery_mv = r
                    .get::<_, Option<i64>>(2)?
                    .and_then(|v| u16::try_from(v).ok());
                let battery_pct = r
                    .get::<_, Option<i64>>(3)?
                    .and_then(|v| u8::try_from(v).ok());
                let temperature_c = r
                    .get::<_, Option<i64>>(4)?
                    .and_then(|v| i8::try_from(v).ok());
                let rssi = r
                    .get::<_, Option<i64>>(5)?
                    .and_then(|v| i16::try_from(v).ok());
                let route_kind: String = r.get(6)?;
                let cap_wire = u8::try_from(r.get::<_, i64>(7)?).unwrap_or(0);
                Ok((
                    device_key,
                    TelemetrySample {
                        timestamp_ms: observed_at_ms,
                        battery_mv,
                        battery_percent: battery_pct,
                        temperature_c,
                        rssi,
                        route_kind,
                    },
                    cap_wire,
                ))
            })
            .map_err(|e| format!("failed to iterate telemetry_samples: {e}"))?;

        let mut by_device: BTreeMap<String, VecDeque<TelemetrySample>> = BTreeMap::new();
        let mut last_persisted: BTreeMap<String, PersistedTelemetryKey> = BTreeMap::new();
        for row in rows {
            let (device_key, sample, cap_wire) =
                row.map_err(|e| format!("failed to decode telemetry row: {e}"))?;
            last_persisted.insert(
                device_key.clone(),
                PersistedTelemetryKey::from_sample(&sample, cap_wire),
            );
            let ring = by_device.entry(device_key).or_default();
            if ring.len() >= MAX_TELEMETRY_SAMPLES_PER_DEVICE {
                ring.pop_front();
            }
            ring.push_back(sample);
        }
        Ok((by_device, last_persisted))
    });

    if let Ok(Some((by_device, last_persisted))) = loaded {
        let mut store = telemetry_store().lock().unwrap_or_else(|e| e.into_inner());
        store.by_device = by_device;
        store.last_persisted = last_persisted;
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn persist_telemetry_sample(device_key: &str, key: &PersistedTelemetryKey) {
    let _ = crate::studio_db::with_studio_db(|conn, _dir| {
        conn.execute(
            "INSERT INTO telemetry_samples
                (device_key, observed_at_ms, battery_mv, battery_pct,
                 temperature_c, rssi, route_kind, capacity_estimator_wire)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                device_key,
                key.observed_at_ms as i64,
                key.battery_mv.map(i64::from),
                key.battery_pct.map(i64::from),
                key.temperature_c.map(i64::from),
                key.rssi.map(i64::from),
                &key.route_kind,
                i64::from(key.capacity_estimator_wire),
            ],
        )
        .map_err(|e| format!("failed to insert telemetry_samples: {e}"))?;

        conn.execute(
            "DELETE FROM telemetry_samples
             WHERE device_key = ?1
               AND id NOT IN (
                   SELECT id FROM telemetry_samples
                   WHERE device_key = ?1
                   ORDER BY observed_at_ms DESC, id DESC
                   LIMIT ?2
               )",
            rusqlite::params![device_key, MAX_TELEMETRY_SAMPLES_PER_DEVICE as i64],
        )
        .map_err(|e| format!("failed to prune telemetry_samples: {e}"))?;
        Ok(())
    });
}

/// Resolves the device's probed/cached `PowerOption.capacity_estimator` wire
/// value (`1..=5`), defaulting to `0` (`LiIon`) only when unknown (`OD-185`).
pub(crate) fn resolve_device_capacity_estimator(device_key: &str) -> u8 {
    crate::ble::ble_get_cached_tag_config(device_key.to_owned())
        .and_then(|cfg| cfg.capacity_estimator_wire)
        .unwrap_or(0)
}

/// Records a telemetry observation for `device_key` into the bounded per-device
/// ring buffer, persists throttled updates to SQLite, and returns the updated
/// [`DeviceTelemetrySnapshot`].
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
    let normalized_route = if route_kind.trim().is_empty() {
        "ble".to_owned()
    } else {
        route_kind.trim().to_ascii_lowercase()
    };
    let sample = TelemetrySample {
        timestamp_ms,
        battery_mv,
        battery_percent,
        temperature_c,
        rssi,
        route_kind: normalized_route.clone(),
    };
    let candidate = PersistedTelemetryKey::from_sample(&sample, effective_estimator);

    let (snapshot, should_persist) = {
        let mut store = telemetry_store().lock().unwrap_or_else(|e| e.into_inner());
        let ring = store.by_device.entry(hw.clone()).or_default();
        if ring.len() >= MAX_TELEMETRY_SAMPLES_PER_DEVICE {
            ring.pop_front();
        }
        ring.push_back(sample);
        let snap = snapshot_from_ring(&hw, ring);

        let persist = match store.last_persisted.get(&hw) {
            None => true,
            Some(prev) => {
                prev.values_differ(&candidate)
                    || candidate.observed_at_ms.saturating_sub(prev.observed_at_ms)
                        >= TELEMETRY_DISK_THROTTLE_MS
            }
        };
        if persist {
            store.last_persisted.insert(hw.clone(), candidate.clone());
        }
        (snap, persist)
    };

    #[cfg(not(target_arch = "wasm32"))]
    if should_persist {
        persist_telemetry_sample(&hw, &candidate);
    }
    #[cfg(target_arch = "wasm32")]
    let _ = should_persist;

    snapshot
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
