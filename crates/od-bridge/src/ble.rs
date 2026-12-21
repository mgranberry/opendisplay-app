//! OD-104: Bridged BLE GATT adapter (`universal_ble` <-> `od_host::ble::contract`).
//!
//! Keeps queueing, retries, timeouts, protocol framing, and image encoding in Rust.
//! Flutter/Android only executes opaque platform GATT commands emitted on
//! [`BleBridgeCommand`] and forwards raw callbacks tagged with explicit IDs.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use od_host::ble::contract::{
    discover_opendisplay_characteristic, BleAdapterSession, BleAdvertisementInput,
    BleCharacteristicCandidate, BleCharacteristicProps, BleConnectionId, BleDeviceKey,
    BleManufacturerPayload, BleMtuLimits, BleScanTracker, BleSessionEvent, BleWriteMode,
    BleWriteToken, ScanGeneration, BLE_MAX_REQUESTED_MTU, OPENDISPLAY_CHAR_UUID_16,
    OPENDISPLAY_SERVICE_UUID_16,
};
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{
    CalibrationSummary, CallerId, CallerPermissions, ConnectFailureKind, ConnectionGeneration,
    ConnectionHandle, CoordinatorConfig, CoordinatorEffect, CoordinatorEvent, DeviceId,
    FailureReason, JobSpec, RouteCapabilities, RouteId, RouteKind, RouteSelection, TerminalOutcome,
    TimeoutPhase, WriteId,
};
use od_host::coordinator::Coordinator;
use od_host::report::{opcode_label, CommandTimingEvent, TransportMetrics};
use od_host::scripted::load_named_fixture;
use od_host::update::{
    AsyncClock, AsyncTransport, Diff, Display, IndexedFrame, UpdateError, UpdateKind, UpdateOptions,
};
use od_imaging::{ColorScheme, FrameLayout};
use od_photo::{
    dither_image_bytes, dither_rgba, CalibrationEntry, DecodeLimits, DisplayPalette,
    DitherAlgorithm, FitMode, Rotation, SourceTransform,
};
use od_proto::generated::wire_constants as wire;

use crate::frb_generated::StreamSink;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleMsdEntry {
    pub company_id: u16,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleAdvInput {
    pub scan_generation: u64,
    pub device_key: String,
    pub local_name: Option<String>,
    pub service_uuids_16: Vec<u16>,
    pub manufacturer_entries: Vec<BleMsdEntry>,
    pub mac_hint: Option<Vec<u8>>,
    pub rssi: Option<i16>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleDiscoveredTag {
    pub device_key: String,
    pub scan_generation: u64,
    pub local_name: Option<String>,
    pub rssi: Option<i16>,
    pub has_msd: bool,
    pub battery_mv: Option<u16>,
    pub temperature_c: Option<i8>,
    pub msd_error: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleIngestResult {
    pub accepted: bool,
    pub status: String,
    pub tag: Option<BleDiscoveredTag>,
}

/// Single source of truth for Rust coordinator and Dart GATT timeout budgets.
///
/// Compile-time assertions guarantee every platform GATT call times out strictly
/// before the enclosing Rust coordinator timer fires, preventing hung Android
/// GATT callbacks from trapping `_cmdQueue` or racing coordinator timeouts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleTimeoutBudget {
    pub connect_timeout_ms: u64,
    pub upload_inactivity_timeout_ms: u64,
    pub refresh_timeout_ms: u64,
    pub gatt_connect_ms: u64,
    pub gatt_discover_ms: u64,
    pub gatt_mtu_ms: u64,
    pub gatt_subscribe_ms: u64,
    pub gatt_write_ms: u64,
    pub gatt_disconnect_ms: u64,
    pub cmd_queue_drain_ms: u64,
}

pub const BLE_TIMEOUT_BUDGET: BleTimeoutBudget = BleTimeoutBudget {
    connect_timeout_ms: 15_000,
    upload_inactivity_timeout_ms: 30_000,
    refresh_timeout_ms: 60_000,
    gatt_connect_ms: 12_000,
    gatt_discover_ms: 8_000,
    gatt_mtu_ms: 3_000,
    gatt_subscribe_ms: 3_000,
    gatt_write_ms: 8_000,
    gatt_disconnect_ms: 3_000,
    cmd_queue_drain_ms: 4_000,
};

const _: () = {
    assert!(BLE_TIMEOUT_BUDGET.gatt_connect_ms < BLE_TIMEOUT_BUDGET.connect_timeout_ms);
    assert!(
        BLE_TIMEOUT_BUDGET.gatt_discover_ms
            + BLE_TIMEOUT_BUDGET.gatt_mtu_ms
            + BLE_TIMEOUT_BUDGET.gatt_subscribe_ms
            < BLE_TIMEOUT_BUDGET.connect_timeout_ms
    );
    assert!(BLE_TIMEOUT_BUDGET.gatt_write_ms < BLE_TIMEOUT_BUDGET.upload_inactivity_timeout_ms);
    assert!(BLE_TIMEOUT_BUDGET.gatt_disconnect_ms < BLE_TIMEOUT_BUDGET.cmd_queue_drain_ms);
};

impl BleTimeoutBudget {
    pub fn coordinator_config(self) -> CoordinatorConfig {
        CoordinatorConfig {
            connect_timeout_ms: self.connect_timeout_ms,
            refresh_timeout_ms: self.refresh_timeout_ms,
            upload_inactivity_timeout_ms: self.upload_inactivity_timeout_ms,
            ..CoordinatorConfig::default()
        }
    }
}

pub fn ble_timeout_budget() -> BleTimeoutBudget {
    BLE_TIMEOUT_BUDGET
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleBridgeCommand {
    pub kind: String,
    pub connection_id: u64,
    pub device_key: String,
    pub subscription_id: u64,
    pub write_token: u64,
    pub with_response: bool,
    pub requested_mtu: u32,
    pub data: Vec<u8>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleEffectiveLimits {
    pub connection_id: u64,
    pub att_mtu: Option<u32>,
    pub max_write_value: u32,
    pub max_write_nr_value: u32,
}

#[derive(Clone, Debug)]
pub struct BleUploadSessionRequest {
    pub channel_id: u64,
    pub job_id: u64,
    pub device_key: String,
    pub simulated: bool,
    pub fixture_name: Option<String>,
    pub width: u16,
    pub height: u16,
    pub color_scheme_wire: u8,
    pub drive_mode: Option<u8>,
    pub rgba: Vec<u8>,
    pub encoded_image: Vec<u8>,
    pub rotation_deg: u16,
    pub fit_mode: String,
    pub contrast: f64,
    pub auto_contrast: bool,
    pub algorithm: String,
    pub refresh_mode: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleSessionReport {
    pub job_id: u64,
    pub connection_id: u64,
    pub device_key: String,
    pub simulated: bool,
    pub att_mtu: Option<u32>,
    pub max_write_value: u32,
    pub max_write_nr_value: u32,
    pub config_read_ok: bool,
    pub panel_width: u16,
    pub panel_height: u16,
    pub color_scheme_wire: u8,
    pub compressed_upload: bool,
    pub outcome: String,
    pub writes: u64,
    pub retransmissions: u64,
    pub raw_bytes: u64,
    pub encoded_bytes: u64,
    pub transfer_us: u64,
    pub refresh_us: u64,
    pub e2e_us: u64,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleDriveMode {
    pub mode_index: u8,
    pub name: String,
    pub color_scheme_wire: u8,
    pub passes: u8,
    pub supported: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleProbedTagConfig {
    pub device_key: String,
    pub config_read_ok: bool,
    pub panel_width: u16,
    pub panel_height: u16,
    pub color_scheme_wire: u8,
    pub has_calibration: bool,
    pub drive_modes: Vec<BleDriveMode>,
    pub friendly_name: Option<String>,
    pub model_name: Option<String>,
    pub manufacturer_name: Option<String>,
    pub device_location: Option<String>,
    pub active_width_mm: u16,
    pub active_height_mm: u16,
    pub screen_diagonal_tenths_inch: u16,
    pub display_count: u8,
}

const UPLOAD_PROGRESS_START: f64 = 0.25;
const UPLOAD_PROGRESS_END: f64 = 0.92;
const UPLOAD_PROGRESS_SPAN: f64 = UPLOAD_PROGRESS_END - UPLOAD_PROGRESS_START;

#[derive(Clone, Debug, PartialEq)]
pub struct BleProgressEvent {
    pub job_id: u64,
    pub stage: String,
    pub fraction: f64,
    pub bytes_sent: u64,
    pub bytes_acked: u64,
    pub total_bytes: u64,
    pub writes: u64,
    pub elapsed_ms: u64,
    pub panel_width: u16,
    pub panel_height: u16,
    pub color_scheme_wire: u8,
}

#[derive(Default)]
struct ScanRegistry {
    tracker: BleScanTracker,
    active: bool,
}

fn scan_registry() -> &'static Mutex<ScanRegistry> {
    static REG: OnceLock<Mutex<ScanRegistry>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(ScanRegistry::default()))
}

pub fn ble_scan_start() -> u64 {
    let mut reg = scan_registry().lock().unwrap_or_else(|e| e.into_inner());
    reg.active = true;
    reg.tracker.start_scan().0
}

pub fn ble_scan_stop(scan_gen: u64) {
    let mut reg = scan_registry().lock().unwrap_or_else(|e| e.into_inner());
    if reg.tracker.current_generation().0 == scan_gen {
        reg.active = false;
    }
}

pub fn ble_list_discovered_tags() -> Vec<BleDiscoveredTag> {
    let reg = scan_registry().lock().unwrap_or_else(|e| e.into_inner());
    reg.tracker
        .devices()
        .map(|d| BleDiscoveredTag {
            device_key: d.device_key.0.clone(),
            scan_generation: d.scan_generation.0,
            local_name: d.local_name.clone(),
            rssi: d.rssi,
            has_msd: d.msd.is_some(),
            battery_mv: d.msd.map(|m| m.battery_mv),
            temperature_c: d
                .msd
                .map(|m| i8::try_from(m.temperature_half_c / 2).unwrap_or(i8::MAX)),
            msd_error: d.msd_error.map(|e| format!("{e:?}")),
        })
        .collect()
}

pub fn ble_ingest_advertisement(input: BleAdvInput) -> BleIngestResult {
    let mut reg = scan_registry().lock().unwrap_or_else(|e| e.into_inner());
    if !reg.active || reg.tracker.current_generation().0 != input.scan_generation {
        return BleIngestResult {
            accepted: false,
            status: "stale_generation".to_owned(),
            tag: None,
        };
    }

    let mac_hint = input.mac_hint.as_ref().and_then(|bytes| {
        if bytes.len() == 6 {
            Some([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]])
        } else {
            None
        }
    });
    let msd_entries: Vec<BleManufacturerPayload<'_>> = input
        .manufacturer_entries
        .iter()
        .map(|e| BleManufacturerPayload::Separated {
            company_id: e.company_id,
            payload: e.payload.as_slice(),
        })
        .collect();
    let adv_input = BleAdvertisementInput {
        device_key: BleDeviceKey(input.device_key.clone()),
        scan_generation: ScanGeneration(input.scan_generation),
        local_name: input.local_name.clone(),
        service_uuids_16: &input.service_uuids_16,
        manufacturer_data: &msd_entries,
        mac_hint,
        rssi: input.rssi,
    };

    match reg.tracker.ingest(&adv_input) {
        Ok(true) => {
            let tag = reg
                .tracker
                .devices()
                .find(|d| d.device_key.0 == input.device_key)
                .map(|d| BleDiscoveredTag {
                    device_key: d.device_key.0.clone(),
                    scan_generation: d.scan_generation.0,
                    local_name: d.local_name.clone(),
                    rssi: d.rssi,
                    has_msd: d.msd.is_some(),
                    battery_mv: d.msd.map(|m| m.battery_mv),
                    temperature_c: d
                        .msd
                        .map(|m| i8::try_from(m.temperature_half_c / 2).unwrap_or(i8::MAX)),
                    msd_error: d.msd_error.map(|e| format!("{e:?}")),
                });
            BleIngestResult {
                accepted: true,
                status: "ok".to_owned(),
                tag,
            }
        }
        Ok(false) => BleIngestResult {
            accepted: false,
            status: "stale_generation".to_owned(),
            tag: None,
        },
        Err(err) => BleIngestResult {
            accepted: false,
            status: format!("{err:?}"),
            tag: None,
        },
    }
}

struct ActiveConnection {
    session_id: u64,
    channel_id: u64,
    device_id: DeviceId,
    route_id: RouteId,
    device_key: String,
    handle: ConnectionHandle,
    generation: ConnectionGeneration,
    subscription_id: u64,
    session: Option<BleAdapterSession>,
    pending_writes: HashMap<u64, WriteId>, // BleWriteToken.0 -> Coordinator WriteId
}

pub(crate) struct BleSessionState {
    pub(crate) channel_id: u64,
    pub(crate) job_id: u64,
    pub(crate) device_key: String,
    pub(crate) expected_total_bytes: u64,
    pub(crate) wire_payload_bytes_sent: u64,
    pub(crate) wire_payload_bytes_acked: u64,
    pub(crate) last_progress_emit_ms: u64,
    pub(crate) last_progress_fraction: f64,
    pub(crate) active_panel_width: u16,
    pub(crate) active_panel_height: u16,
    pub(crate) active_color_scheme_wire: u8,
    pub(crate) actually_compressed: bool,
    pub(crate) events: VecDeque<CoordinatorEvent>,
    pub(crate) waker: Option<Waker>,
    pub(crate) metrics: TransportMetrics,
    pub(crate) start_instant: Option<Instant>,
}

impl BleSessionState {
    fn new(channel_id: u64, job_id: u64, device_key: String) -> Self {
        Self {
            channel_id,
            job_id,
            device_key,
            expected_total_bytes: 0,
            wire_payload_bytes_sent: 0,
            wire_payload_bytes_acked: 0,
            last_progress_emit_ms: 0,
            last_progress_fraction: 0.0,
            active_panel_width: 0,
            active_panel_height: 0,
            active_color_scheme_wire: 0xFF,
            actually_compressed: false,
            events: VecDeque::new(),
            waker: None,
            metrics: TransportMetrics::default(),
            start_instant: Some(Instant::now()),
        }
    }

    fn reset_wire_payload_for_start(&mut self) {
        self.wire_payload_bytes_sent = 0;
        self.wire_payload_bytes_acked = 0;
    }

    fn elapsed_us(&self) -> u64 {
        self.start_instant
            .map(|t| u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }

    fn push_event(&mut self, ev: CoordinatorEvent) {
        self.events.push_back(ev);
        if let Some(w) = self.waker.take() {
            w.wake();
        }
    }
}

type CommandSinkFn = Box<dyn Fn(BleBridgeCommand) + Send + Sync>;
type ProgressSinkFn = Box<dyn Fn(BleProgressEvent) + Send + Sync>;

#[derive(Default)]
pub(crate) struct BridgeHub {
    next_conn_id: u64,
    next_sub_id: u64,
    next_session_id: u64,
    next_channel_id: u64,
    command_sinks: HashMap<u64, CommandSinkFn>,
    progress_sinks: HashMap<u64, ProgressSinkFn>,
    pub(crate) sessions: HashMap<u64, BleSessionState>,
    pub(crate) active_devices: HashMap<String, u64>,
    pub(crate) known_panels: HashMap<String, (u16, u16, ColorScheme)>,
    pub(crate) known_palettes: HashMap<(String, u8, Option<u8>), DisplayPalette>,
    pub(crate) known_configs: HashMap<String, BleProbedTagConfig>,
    pub(crate) known_baselines: HashMap<String, (u32, IndexedFrame)>,
    connections: HashMap<u64, ActiveConnection>,
}

impl BridgeHub {
    /// Returns a verified `(etag, frame)` baseline when `device_key` has a cached
    /// 1bpp mono frame matching `frame`'s dimensions.
    pub(crate) fn lookup_partial_baseline(
        &self,
        device_key: &str,
        frame: &IndexedFrame,
    ) -> Option<(u32, IndexedFrame)> {
        if frame.scheme != ColorScheme::Mono1Bpp {
            return None;
        }
        self.known_baselines
            .get(device_key)
            .filter(|(_, prev)| {
                prev.width == frame.width
                    && prev.height == frame.height
                    && prev.scheme == ColorScheme::Mono1Bpp
            })
            .cloned()
    }

    pub(crate) fn invalidate_baseline(&mut self, device_key: &str) {
        self.known_baselines.remove(device_key);
    }

    /// Updates or clears the cached partial baseline after a completed upload.
    pub(crate) fn record_upload_outcome(
        &mut self,
        device_key: &str,
        frame: &IndexedFrame,
        out: &od_host::update::UpdateOutcome,
    ) {
        if frame.scheme == ColorScheme::Mono1Bpp {
            if let Some(new_etag) = out.committed_etag {
                self.known_baselines
                    .insert(device_key.to_owned(), (new_etag, frame.clone()));
            } else if !out.unchanged {
                self.known_baselines.remove(device_key);
            }
        } else {
            self.known_baselines.remove(device_key);
        }
    }

    fn alloc_conn_id(&mut self) -> u64 {
        self.next_conn_id += 1;
        self.next_conn_id
    }

    fn alloc_sub_id(&mut self) -> u64 {
        self.next_sub_id += 1;
        self.next_sub_id
    }

    fn emit_command_for(&self, channel_id: u64, cmd: BleBridgeCommand) {
        if let Some(sink) = self.command_sinks.get(&channel_id) {
            sink(cmd);
        }
    }

    /// Broadcasts a LAN progress event to all registered progress sinks.
    pub(crate) fn emit_lan_progress(&self, ev: BleProgressEvent) {
        for sink in self.progress_sinks.values() {
            sink(ev.clone());
        }
    }

    pub(crate) fn emit_session_progress(
        &mut self,
        session_id: u64,
        stage: &str,
        fraction: f64,
        bytes_sent: u64,
        bytes_acked: u64,
        total_bytes: u64,
    ) {
        let Some(sess) = self.sessions.get_mut(&session_id) else {
            return;
        };
        let elapsed_ms = sess.elapsed_us() / 1_000;
        let clamped = fraction.clamp(0.0, 1.0);
        let clamped_sent = if total_bytes > 0 {
            bytes_sent.min(total_bytes)
        } else {
            bytes_sent
        };
        let clamped_acked = bytes_acked.min(clamped_sent);
        sess.last_progress_emit_ms = elapsed_ms;
        sess.last_progress_fraction = clamped;
        let channel_id = sess.channel_id;
        let ev = BleProgressEvent {
            job_id: sess.job_id,
            stage: stage.to_owned(),
            fraction: clamped,
            bytes_sent: clamped_sent,
            bytes_acked: clamped_acked,
            total_bytes,
            writes: sess.metrics.image_writes as u64,
            elapsed_ms,
            panel_width: sess.active_panel_width,
            panel_height: sess.active_panel_height,
            color_scheme_wire: sess.active_color_scheme_wire,
        };
        if let Some(sink) = self.progress_sinks.get(&channel_id) {
            sink(ev);
        }
    }

    /// Emits a terminal progress event (`"completed"`, `"cancelled"`, `"error"`)
    /// for `session_id` using post-compression `expected_total_bytes` when known.
    pub(crate) fn emit_session_terminal_progress(
        &mut self,
        session_id: u64,
        stage: &str,
        fallback_total: u64,
    ) {
        let Some(sess) = self.sessions.get(&session_id) else {
            return;
        };
        let total = if sess.expected_total_bytes > 0 {
            sess.expected_total_bytes
        } else {
            fallback_total
        };
        let (fraction, bytes_sent, bytes_acked) = if stage == "completed" {
            (1.0, total, total)
        } else {
            (
                sess.last_progress_fraction.clamp(0.0, 1.0),
                sess.wire_payload_bytes_sent.min(total),
                sess.wire_payload_bytes_acked.min(total),
            )
        };
        self.emit_session_progress(session_id, stage, fraction, bytes_sent, bytes_acked, total);
    }

    #[cfg(test)]
    pub(crate) fn register_test_progress_sink(
        &mut self,
        channel_id: u64,
        handler: impl Fn(BleProgressEvent) + Send + Sync + 'static,
    ) {
        self.progress_sinks.insert(channel_id, Box::new(handler));
    }

    #[cfg(test)]
    pub(crate) fn insert_test_session(
        &mut self,
        session_id: u64,
        channel_id: u64,
        job_id: u64,
        device_key: &str,
        expected_total_bytes: u64,
    ) {
        let mut s = BleSessionState::new(channel_id, job_id, device_key.to_owned());
        s.expected_total_bytes = expected_total_bytes;
        self.sessions.insert(session_id, s);
    }

    fn push_session_event(&mut self, session_id: u64, ev: CoordinatorEvent) {
        if let Some(sess) = self.sessions.get_mut(&session_id) {
            sess.push_event(ev);
        }
    }

    fn dispatch_rx_frames(
        &mut self,
        session_id: u64,
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        frames: Vec<Vec<u8>>,
        elapsed_us: u64,
    ) {
        for frame in frames {
            let label = opcode_label("rx", &frame);
            if matches!(label, "DIRECT_END_ACK" | "PIPE_END_ACK") {
                let total = if let Some(sess) = self.sessions.get_mut(&session_id) {
                    sess.metrics.end_ack_us = Some(elapsed_us);
                    let t = if sess.expected_total_bytes > 0 {
                        sess.expected_total_bytes
                    } else {
                        sess.wire_payload_bytes_sent
                            .max(sess.metrics.encoded_bytes as u64)
                    };
                    sess.wire_payload_bytes_sent = t;
                    sess.wire_payload_bytes_acked = t;
                    Some(t)
                } else {
                    None
                };
                if let Some(t) = total {
                    self.emit_session_progress(
                        session_id,
                        "refreshing",
                        UPLOAD_PROGRESS_END,
                        t,
                        t,
                        t,
                    );
                }
            } else if label == "REFRESH_COMPLETE" {
                if let Some(sess) = self.sessions.get_mut(&session_id) {
                    sess.metrics.refresh_us = Some(elapsed_us);
                }
            }
            if let Some(sess) = self.sessions.get_mut(&session_id) {
                sess.metrics.record_command(CommandTimingEvent {
                    offset_us: elapsed_us,
                    dir: "rx",
                    label,
                    bytes: frame.len(),
                });
                sess.push_event(CoordinatorEvent::Notification {
                    device_id,
                    handle,
                    generation,
                    frame,
                });
            }
        }
    }
}

pub(crate) fn bridge_hub() -> &'static Mutex<BridgeHub> {
    static HUB: OnceLock<Mutex<BridgeHub>> = OnceLock::new();
    HUB.get_or_init(|| Mutex::new(BridgeHub::default()))
}

pub fn ble_allocate_channel_id() -> u64 {
    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
    hub.next_channel_id += 1;
    hub.next_channel_id
}

pub fn ble_open_command_channel(channel_id: u64, sink: StreamSink<BleBridgeCommand>) {
    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
    hub.command_sinks.insert(
        channel_id,
        Box::new(move |cmd| {
            let _ = sink.add(cmd);
        }),
    );
}

pub fn ble_open_progress_channel(channel_id: u64, sink: StreamSink<BleProgressEvent>) {
    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
    hub.progress_sinks.insert(
        channel_id,
        Box::new(move |ev| {
            let _ = sink.add(ev);
        }),
    );
}

pub fn ble_close_channel(channel_id: u64) {
    let _ = ble_retire_channel(channel_id, "channel_closed".to_owned());
    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
    hub.command_sinks.remove(&channel_id);
    hub.progress_sinks.remove(&channel_id);
}

#[cfg(test)]
fn set_test_command_handler(handler: impl Fn(BleBridgeCommand) + Send + Sync + 'static) {
    set_test_command_handler_for(0, handler);
}

#[cfg(test)]
fn set_test_command_handler_for(
    channel_id: u64,
    handler: impl Fn(BleBridgeCommand) + Send + Sync + 'static,
) {
    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
    hub.command_sinks.insert(channel_id, Box::new(handler));
}

pub fn ble_on_connected(connection_id: u64) -> bool {
    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
    let sub_id = hub.alloc_sub_id();
    let Some(conn) = hub.connections.get_mut(&connection_id) else {
        return false;
    };
    conn.subscription_id = sub_id;
    let device_key = conn.device_key.clone();
    let channel_id = conn.channel_id;
    hub.emit_command_for(
        channel_id,
        BleBridgeCommand {
            kind: "discover_and_subscribe".to_owned(),
            connection_id,
            device_key,
            subscription_id: sub_id,
            write_token: 0,
            with_response: true,
            requested_mtu: u32::try_from(BLE_MAX_REQUESTED_MTU).unwrap_or(512),
            data: Vec::new(),
            reason: None,
        },
    );
    true
}

#[allow(clippy::too_many_arguments)]
pub fn ble_on_gatt_ready(
    connection_id: u64,
    subscription_id: u64,
    write: bool,
    write_without_response: bool,
    notify: bool,
    att_mtu: Option<u32>,
    max_write_override: Option<u32>,
    max_write_nr_override: Option<u32>,
) -> Result<BleEffectiveLimits, String> {
    let candidates = [BleCharacteristicCandidate {
        service_uuid_16: OPENDISPLAY_SERVICE_UUID_16,
        char_uuid_16: OPENDISPLAY_CHAR_UUID_16,
        props: BleCharacteristicProps {
            write,
            write_without_response,
            notify,
        },
    }];
    let disc = discover_opendisplay_characteristic(&candidates).map_err(|e| e.to_string())?;
    let limits = BleMtuLimits::from_att_mtu(
        att_mtu.map(|m| m as usize),
        max_write_override.map(|v| v as usize),
        max_write_nr_override.map(|v| v as usize),
    );

    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
    let Some(conn) = hub.connections.get_mut(&connection_id) else {
        return Err("stale connection_id".to_owned());
    };
    if conn.subscription_id != subscription_id {
        return Err("stale subscription_id".to_owned());
    }
    let mut sess = BleAdapterSession::new(BleConnectionId(connection_id), disc, limits, false, 4);
    sess.install_listener().map_err(|e| e.to_string())?;
    sess.finish_subscribe(Ok(())).map_err(|e| e.to_string())?;
    let ev = CoordinatorEvent::Connected {
        device_id: conn.device_id,
        route_id: conn.route_id,
        handle: conn.handle,
        generation: conn.generation,
    };
    let session_id = conn.session_id;
    conn.session = Some(sess);
    hub.push_session_event(session_id, ev);
    hub.emit_session_progress(session_id, "probing", 0.15, 0, 0, 0);

    Ok(BleEffectiveLimits {
        connection_id,
        att_mtu,
        max_write_value: u32::try_from(limits.max_write_value).unwrap_or(u32::MAX),
        max_write_nr_value: u32::try_from(limits.max_write_nr_value).unwrap_or(u32::MAX),
    })
}

pub fn ble_on_gatt_error(connection_id: u64, reason: String) -> bool {
    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut conn) = hub.connections.remove(&connection_id) else {
        return false;
    };
    if let Some(mut sess) = conn.session.take() {
        let _ = sess.retire(&reason);
    }
    hub.push_session_event(
        conn.session_id,
        CoordinatorEvent::ConnectFailed {
            device_id: conn.device_id,
            route_id: conn.route_id,
            generation: conn.generation,
            kind: ConnectFailureKind::Transport,
            reason,
        },
    );
    true
}

pub fn ble_on_write_complete(connection_id: u64, write_token: u64, error: Option<String>) -> bool {
    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
    let Some(session_id) = hub.connections.get(&connection_id).map(|c| c.session_id) else {
        return false;
    };
    let elapsed_us = hub
        .sessions
        .get(&session_id)
        .map(BleSessionState::elapsed_us)
        .unwrap_or(0);
    let Some(conn) = hub.connections.get_mut(&connection_id) else {
        return false;
    };
    let Some(sess) = conn.session.as_mut() else {
        return false;
    };
    let token = BleWriteToken(write_token);
    let device_id = conn.device_id;
    let handle = conn.handle;
    let generation = conn.generation;
    let coord_write_id = conn.pending_writes.remove(&write_token);

    let accepted = match error {
        None => sess
            .on_write_completed(BleConnectionId(connection_id), token)
            .unwrap_or(false),
        Some(_) => sess.on_write_failed(BleConnectionId(connection_id), token),
    };
    if !accepted {
        return false;
    }

    if let Some(write_id) = coord_write_id {
        if let Some(err) = error {
            hub.push_session_event(
                session_id,
                CoordinatorEvent::WriteFailed {
                    device_id,
                    handle,
                    generation,
                    write_id,
                    reason: err,
                },
            );
        } else {
            // Drain the WriteCompleted from BleAdapterSession rx_queue.
            let mut frames = Vec::new();
            while let Some(ev) = sess.pop_event() {
                if let BleSessionEvent::Notification { frame, .. } = ev {
                    frames.push(frame);
                }
            }
            hub.dispatch_rx_frames(
                session_id, device_id, handle, generation, frames, elapsed_us,
            );
            if let Some(state) = hub.sessions.get_mut(&session_id) {
                state.metrics.last_local_complete_us = Some(elapsed_us);
            }
            hub.push_session_event(
                session_id,
                CoordinatorEvent::WriteCompleted {
                    device_id,
                    handle,
                    generation,
                    write_id,
                },
            );
        }
    }
    true
}

pub fn ble_on_notification(connection_id: u64, subscription_id: u64, data: Vec<u8>) -> bool {
    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
    let Some(session_id) = hub.connections.get(&connection_id).map(|c| c.session_id) else {
        return false;
    };
    let elapsed_us = hub
        .sessions
        .get(&session_id)
        .map(BleSessionState::elapsed_us)
        .unwrap_or(0);
    let Some(conn) = hub.connections.get_mut(&connection_id) else {
        return false;
    };
    if conn.subscription_id != subscription_id {
        return false;
    }
    let Some(sess) = conn.session.as_mut() else {
        return false;
    };
    let device_id = conn.device_id;
    let handle = conn.handle;
    let generation = conn.generation;
    let ok = sess
        .on_notification(BleConnectionId(connection_id), data)
        .unwrap_or(false);
    if !ok {
        return false;
    }

    let mut frames = Vec::new();
    while let Some(ev) = sess.pop_event() {
        if let BleSessionEvent::Notification { frame, .. } = ev {
            frames.push(frame);
        }
    }
    hub.dispatch_rx_frames(
        session_id, device_id, handle, generation, frames, elapsed_us,
    );
    true
}

pub fn ble_on_disconnected(connection_id: u64, reason: String) -> bool {
    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut conn) = hub.connections.remove(&connection_id) else {
        return false;
    };
    if let Some(mut sess) = conn.session.take() {
        let _ = sess.retire(&reason);
    }
    hub.push_session_event(
        conn.session_id,
        CoordinatorEvent::Disconnected {
            device_id: conn.device_id,
            handle: conn.handle,
            generation: conn.generation,
        },
    );
    true
}

pub fn ble_retire_channel(channel_id: u64, reason: String) -> u32 {
    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
    let ids: Vec<u64> = hub
        .connections
        .iter()
        .filter(|(_, c)| c.channel_id == channel_id)
        .map(|(id, _)| *id)
        .collect();
    let count = u32::try_from(ids.len()).unwrap_or(u32::MAX);
    for id in ids {
        if let Some(mut conn) = hub.connections.remove(&id) {
            if let Some(mut sess) = conn.session.take() {
                let _ = sess.retire(&reason);
            }
            hub.emit_command_for(
                conn.channel_id,
                BleBridgeCommand {
                    kind: "disconnect".to_owned(),
                    connection_id: id,
                    device_key: conn.device_key.clone(),
                    subscription_id: conn.subscription_id,
                    write_token: 0,
                    with_response: true,
                    requested_mtu: 0,
                    data: Vec::new(),
                    reason: Some(reason.clone()),
                },
            );
            hub.push_session_event(
                conn.session_id,
                CoordinatorEvent::Disconnected {
                    device_id: conn.device_id,
                    handle: conn.handle,
                    generation: conn.generation,
                },
            );
        }
    }
    count
}

pub fn ble_retire_all(reason: String) -> u32 {
    {
        let mut reg = scan_registry().lock().unwrap_or_else(|e| e.into_inner());
        reg.active = false;
    }
    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
    let ids: Vec<u64> = hub.connections.keys().copied().collect();
    let count = u32::try_from(ids.len()).unwrap_or(u32::MAX);
    for id in ids {
        if let Some(mut conn) = hub.connections.remove(&id) {
            if let Some(mut sess) = conn.session.take() {
                let _ = sess.retire(&reason);
            }
            hub.emit_command_for(
                conn.channel_id,
                BleBridgeCommand {
                    kind: "disconnect".to_owned(),
                    connection_id: id,
                    device_key: conn.device_key.clone(),
                    subscription_id: conn.subscription_id,
                    write_token: 0,
                    with_response: true,
                    requested_mtu: 0,
                    data: Vec::new(),
                    reason: Some(reason.clone()),
                },
            );
            hub.push_session_event(
                conn.session_id,
                CoordinatorEvent::Disconnected {
                    device_id: conn.device_id,
                    handle: conn.handle,
                    generation: conn.generation,
                },
            );
        }
    }
    count
}

#[derive(Clone, Default)]
struct BridgedBleTransport {
    session_id: u64,
    channel_id: u64,
    device_key: String,
    active_conn_id: Arc<Mutex<Option<u64>>>,
}

impl BridgedBleTransport {
    fn new(session_id: u64, channel_id: u64, device_key: impl Into<String>) -> Self {
        Self {
            session_id,
            channel_id,
            device_key: device_key.into(),
            active_conn_id: Arc::new(Mutex::new(None)),
        }
    }

    fn metrics_snapshot(&self) -> TransportMetrics {
        bridge_hub()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sessions
            .get(&self.session_id)
            .map(|s| s.metrics.clone())
            .unwrap_or_default()
    }

    fn reset_attempt_metrics(&self) {
        let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = hub.sessions.get_mut(&self.session_id) {
            sess.metrics = TransportMetrics::default();
            sess.start_instant = Some(Instant::now());
        }
    }

    fn current_conn_limits(&self) -> (u64, Option<u32>, u32, u32) {
        let cid = *self
            .active_conn_id
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = cid {
            if let Some(conn) = hub.connections.get(&id) {
                if let Some(sess) = conn.session.as_ref() {
                    let lim = sess.limits();
                    return (
                        id,
                        lim.negotiated_att_mtu.map(|m| m as u32),
                        lim.max_write_value as u32,
                        lim.max_write_nr_value as u32,
                    );
                }
            }
        }
        (0, None, 20, 20)
    }
}

impl AsyncTransport for BridgedBleTransport {
    async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, _now_ms: u64) {
        for eff in effects {
            match eff {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    generation,
                    ..
                } => {
                    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
                    let conn_id = hub.alloc_conn_id();
                    let handle = ConnectionHandle(conn_id);
                    hub.connections.insert(
                        conn_id,
                        ActiveConnection {
                            session_id: self.session_id,
                            channel_id: self.channel_id,
                            device_id,
                            route_id,
                            device_key: self.device_key.clone(),
                            handle,
                            generation,
                            subscription_id: 0,
                            session: None,
                            pending_writes: HashMap::new(),
                        },
                    );
                    *self
                        .active_conn_id
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(conn_id);
                    hub.emit_command_for(
                        self.channel_id,
                        BleBridgeCommand {
                            kind: "connect".to_owned(),
                            connection_id: conn_id,
                            device_key: self.device_key.clone(),
                            subscription_id: 0,
                            write_token: 0,
                            with_response: true,
                            requested_mtu: u32::try_from(BLE_MAX_REQUESTED_MTU).unwrap_or(512),
                            data: Vec::new(),
                            reason: None,
                        },
                    );
                }
                CoordinatorEffect::Disconnect {
                    device_id,
                    handle,
                    generation,
                } => {
                    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
                    let conn_id = handle.0;
                    if let Some(mut conn) = hub.connections.remove(&conn_id) {
                        if let Some(mut sess) = conn.session.take() {
                            let _ = sess.retire("disconnected");
                        }
                        hub.emit_command_for(
                            conn.channel_id,
                            BleBridgeCommand {
                                kind: "disconnect".to_owned(),
                                connection_id: conn_id,
                                device_key: conn.device_key,
                                subscription_id: conn.subscription_id,
                                write_token: 0,
                                with_response: true,
                                requested_mtu: 0,
                                data: Vec::new(),
                                reason: Some("coordinator_disconnect".to_owned()),
                            },
                        );
                    }
                    hub.push_session_event(
                        self.session_id,
                        CoordinatorEvent::Disconnected {
                            device_id,
                            handle,
                            generation,
                        },
                    );
                }
                CoordinatorEffect::CancelConnect { .. } => {
                    let cid = self
                        .active_conn_id
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take();
                    if let Some(conn_id) = cid {
                        let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(mut conn) = hub.connections.remove(&conn_id) {
                            if let Some(mut sess) = conn.session.take() {
                                let _ = sess.retire("connect_cancelled");
                            }
                            hub.emit_command_for(
                                conn.channel_id,
                                BleBridgeCommand {
                                    kind: "disconnect".to_owned(),
                                    connection_id: conn_id,
                                    device_key: conn.device_key,
                                    subscription_id: conn.subscription_id,
                                    write_token: 0,
                                    with_response: true,
                                    requested_mtu: 0,
                                    data: Vec::new(),
                                    reason: Some("connect_cancelled".to_owned()),
                                },
                            );
                        }
                    }
                }
                CoordinatorEffect::Transmit {
                    device_id,
                    handle,
                    generation,
                    write_id,
                    frame,
                    ..
                } => {
                    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
                    let conn_id = handle.0;
                    let op = frame.get(1).copied().map(u32::from).unwrap_or(0);
                    let is_image_data =
                        matches!(op, wire::CMD_DIRECT_WRITE_DATA | wire::CMD_PIPE_WRITE_DATA);
                    let mut progress_to_emit: Option<(f64, u64, u64, u64)> = None;
                    if let Some(state) = hub.sessions.get_mut(&self.session_id) {
                        let elapsed_us = state.elapsed_us();
                        if is_write_start_op(op) {
                            state.reset_wire_payload_for_start();
                        }
                        if op == wire::CMD_PIPE_WRITE_START && frame.len() >= 4 {
                            state.actually_compressed =
                                (frame[3] & (wire::PIPE_FLAG_COMPRESSED as u8)) != 0;
                        } else if op == wire::CMD_DIRECT_WRITE_START {
                            state.actually_compressed = frame.len() >= 6;
                        }
                        if state.metrics.first_write_us.is_none() && is_image_data {
                            state.metrics.first_write_us = Some(elapsed_us);
                        }
                        if is_image_data {
                            let header_len = wire_data_header_len(op);
                            let payload_len =
                                u64::try_from(frame.len().saturating_sub(header_len)).unwrap_or(0);
                            state.metrics.image_writes += 1;
                            state.metrics.encoded_bytes += frame.len();
                            state.wire_payload_bytes_sent =
                                state.wire_payload_bytes_sent.saturating_add(payload_len);
                            state.metrics.last_data_submit_us = Some(elapsed_us);
                            let now_ms = elapsed_us / 1_000;
                            if state.expected_total_bytes > 0
                                && (state.metrics.image_writes % 4 == 1
                                    || now_ms.saturating_sub(state.last_progress_emit_ms) >= 60)
                            {
                                let total = state.expected_total_bytes;
                                let sent = state.wire_payload_bytes_sent.min(total);
                                let acked = state.wire_payload_bytes_acked.min(sent);
                                let acked_ratio = (acked as f64 / total as f64).clamp(0.0, 1.0);
                                progress_to_emit = Some((
                                    UPLOAD_PROGRESS_START + acked_ratio * UPLOAD_PROGRESS_SPAN,
                                    sent,
                                    acked,
                                    total,
                                ));
                            }
                        }
                        state.metrics.record_command(CommandTimingEvent {
                            offset_us: elapsed_us,
                            dir: "tx",
                            label: opcode_label("tx", &frame),
                            bytes: frame.len(),
                        });
                    }
                    if let Some((frac, sent, acked, total)) = progress_to_emit {
                        hub.emit_session_progress(
                            self.session_id,
                            "uploading",
                            frac,
                            sent,
                            acked,
                            total,
                        );
                    }

                    let write_res = {
                        let Some(conn) = hub.connections.get_mut(&conn_id) else {
                            hub.push_session_event(
                                self.session_id,
                                CoordinatorEvent::WriteFailed {
                                    device_id,
                                    handle,
                                    generation,
                                    write_id,
                                    reason: "missing connection".to_owned(),
                                },
                            );
                            continue;
                        };
                        let Some(sess) = conn.session.as_mut() else {
                            hub.push_session_event(
                                self.session_id,
                                CoordinatorEvent::WriteFailed {
                                    device_id,
                                    handle,
                                    generation,
                                    write_id,
                                    reason: "gatt not ready".to_owned(),
                                },
                            );
                            continue;
                        };
                        let mode = if is_image_data && sess.props().write_without_response {
                            BleWriteMode::WithoutResponse
                        } else if sess.props().write {
                            BleWriteMode::WithResponse
                        } else {
                            BleWriteMode::WithoutResponse
                        };
                        sess.begin_write(mode, &frame)
                            .map(|tok| (tok, mode, conn.device_key.clone(), conn.subscription_id))
                    };

                    match write_res {
                        Ok((tok, mode, device_key, sub_id)) => {
                            if let Some(conn) = hub.connections.get_mut(&conn_id) {
                                conn.pending_writes.insert(tok.0, write_id);
                            }
                            hub.emit_command_for(
                                self.channel_id,
                                BleBridgeCommand {
                                    kind: "write".to_owned(),
                                    connection_id: conn_id,
                                    device_key,
                                    subscription_id: sub_id,
                                    write_token: tok.0,
                                    with_response: mode == BleWriteMode::WithResponse,
                                    requested_mtu: 0,
                                    data: frame,
                                    reason: None,
                                },
                            );
                        }
                        Err(err) => {
                            hub.push_session_event(
                                self.session_id,
                                CoordinatorEvent::WriteFailed {
                                    device_id,
                                    handle,
                                    generation,
                                    write_id,
                                    reason: err.to_string(),
                                },
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    async fn next_event(&mut self) -> Option<CoordinatorEvent> {
        struct NextEv {
            session_id: u64,
        }
        impl Future for NextEv {
            type Output = Option<CoordinatorEvent>;
            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
                let Some(sess) = hub.sessions.get_mut(&self.session_id) else {
                    return Poll::Ready(None);
                };
                if let Some(ev) = sess.events.pop_front() {
                    Poll::Ready(Some(ev))
                } else {
                    sess.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        }
        NextEv {
            session_id: self.session_id,
        }
        .await
    }
}

#[derive(Clone)]
struct WallAsyncClock {
    origin: Instant,
}

impl WallAsyncClock {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl AsyncClock for WallAsyncClock {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    async fn sleep_until(&mut self, deadline_ms: u64) {
        let now = self.now_ms();
        if deadline_ms > now {
            let dur = Duration::from_millis(deadline_ms - now);
            #[cfg(not(target_arch = "wasm32"))]
            {
                if tokio::runtime::Handle::try_current().is_ok() {
                    tokio::time::sleep(dur).await;
                    return;
                }
            }
            let done = Arc::new(AtomicBool::new(false));
            let waker_slot: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
            let done_bg = Arc::clone(&done);
            let waker_bg = Arc::clone(&waker_slot);
            std::thread::spawn(move || {
                std::thread::sleep(dur);
                done_bg.store(true, Ordering::SeqCst);
                if let Some(w) = waker_bg.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    w.wake();
                }
            });
            std::future::poll_fn(|cx| {
                if done.load(Ordering::SeqCst) {
                    Poll::Ready(())
                } else {
                    *waker_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(cx.waker().clone());
                    if done.load(Ordering::SeqCst) {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }
            })
            .await;
        }
    }
}

enum Select2<A, B> {
    First(A),
    Second(B),
}

async fn select2<A, B, FA: Future<Output = A>, FB: Future<Output = B>>(
    fa: FA,
    fb: Option<FB>,
) -> Select2<A, B> {
    let mut pa = Box::pin(fa);
    match fb {
        None => Select2::First(pa.await),
        Some(fb) => {
            let mut pb = Box::pin(fb);
            std::future::poll_fn(|cx| {
                if let Poll::Ready(a) = pa.as_mut().poll(cx) {
                    return Poll::Ready(Select2::First(a));
                }
                if let Poll::Ready(b) = pb.as_mut().poll(cx) {
                    return Poll::Ready(Select2::Second(b));
                }
                Poll::Pending
            })
            .await
        }
    }
}

struct BleSessionGuard {
    session_id: u64,
    active_conn_id: Arc<Mutex<Option<u64>>>,
    disconnect_on_drop: bool,
}

impl BleSessionGuard {
    fn new(session_id: u64, active_conn_id: Arc<Mutex<Option<u64>>>) -> Self {
        Self {
            session_id,
            active_conn_id,
            disconnect_on_drop: true,
        }
    }

    fn disarm_disconnect(&mut self) {
        self.disconnect_on_drop = false;
    }
}

impl Drop for BleSessionGuard {
    fn drop(&mut self) {
        let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = hub.sessions.remove(&self.session_id) {
            if hub.active_devices.get(&sess.device_key) == Some(&self.session_id) {
                hub.active_devices.remove(&sess.device_key);
            }
        }
        if !self.disconnect_on_drop {
            return;
        }
        let cid = self
            .active_conn_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let Some(conn_id) = cid else {
            return;
        };
        if let Some(mut conn) = hub.connections.remove(&conn_id) {
            if let Some(mut sess) = conn.session.take() {
                let _ = sess.retire("session_dropped");
            }
            hub.emit_command_for(
                conn.channel_id,
                BleBridgeCommand {
                    kind: "disconnect".to_owned(),
                    connection_id: conn_id,
                    device_key: conn.device_key,
                    subscription_id: conn.subscription_id,
                    write_token: 0,
                    with_response: true,
                    requested_mtu: 0,
                    data: Vec::new(),
                    reason: Some("session_dropped".to_owned()),
                },
            );
            hub.push_session_event(
                conn.session_id,
                CoordinatorEvent::Disconnected {
                    device_id: conn.device_id,
                    handle: conn.handle,
                    generation: conn.generation,
                },
            );
        }
    }
}

type DitherShared = Arc<Mutex<(Option<Result<IndexedFrame, String>>, Option<Waker>)>>;

struct DitherTask {
    panel_w: u16,
    panel_h: u16,
    scheme: ColorScheme,
    palette_sha256: [u8; 32],
    shared: DitherShared,
}

impl DitherTask {
    fn matches(
        &self,
        panel_w: u16,
        panel_h: u16,
        scheme: ColorScheme,
        palette_sha256: [u8; 32],
    ) -> bool {
        self.panel_w == panel_w
            && self.panel_h == panel_h
            && self.scheme == scheme
            && self.palette_sha256 == palette_sha256
    }

    fn is_finished(&self) -> bool {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .is_some()
    }

    async fn wait(self) -> Result<IndexedFrame, String> {
        let shared = self.shared;
        std::future::poll_fn(|cx| {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(res) = guard.0.take() {
                Poll::Ready(res)
            } else {
                guard.1 = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }
}

struct DitherInput {
    rgba: Vec<u8>,
    encoded_image: Vec<u8>,
    rotation_deg: u16,
    fit_mode: String,
    contrast: f64,
    auto_contrast: bool,
    algorithm: String,
}

pub(crate) fn resolve_device_palette(
    device_key: &str,
    scheme: ColorScheme,
    drive_mode: Option<u8>,
    calibrations: &[CalibrationSummary],
) -> Result<DisplayPalette, String> {
    let target_mode = drive_mode.unwrap_or(0);
    let best = calibrations
        .iter()
        .filter(|c| c.mode_index == target_mode || (drive_mode.is_none() && c.mode_index == 0xff))
        .max_by_key(|c| (u8::from(c.mode_index == target_mode), u8::from(c.measured)));

    if let Some(cal) = best {
        let entries: Vec<CalibrationEntry> = cal
            .entries
            .iter()
            .map(|e| CalibrationEntry {
                code: e.code,
                l_x100: e.lab_x100[0],
                a_x100: e.lab_x100[1],
                b_x100: e.lab_x100[2],
            })
            .collect();
        if let Ok(pal) = DisplayPalette::from_calibration(
            format!("device-0xb0:{device_key}"),
            scheme,
            cal.measured,
            &entries,
        ) {
            return Ok(pal);
        }
    }
    DisplayPalette::builtin(scheme).map_err(|e| e.to_string())
}

fn spawn_dither_task(
    panel_w: u16,
    panel_h: u16,
    scheme: ColorScheme,
    palette: DisplayPalette,
    input: DitherInput,
) -> DitherTask {
    let palette_sha256 = palette.provenance().sha256;
    let shared: DitherShared = Arc::new(Mutex::new((None, None)));
    let bg = Arc::clone(&shared);
    std::thread::spawn(move || {
        let res = (|| -> Result<IndexedFrame, String> {
            let algorithm = input
                .algorithm
                .parse::<DitherAlgorithm>()
                .unwrap_or(DitherAlgorithm::Burkes);
            let contrast = if input.contrast.is_finite() && input.contrast >= 0.0 {
                input.contrast
            } else {
                1.0
            };
            let settings = crate::api::resolve_render_settings(
                scheme,
                algorithm,
                contrast,
                1.0,
                1.0,
                input.auto_contrast,
            );
            let rendered = if !input.encoded_image.is_empty() {
                let user_rotation = match input.rotation_deg % 360 {
                    90 => Rotation::Deg90,
                    180 => Rotation::Deg180,
                    270 => Rotation::Deg270,
                    _ => Rotation::Deg0,
                };
                let fit = input.fit_mode.parse::<FitMode>().unwrap_or(FitMode::Cover);
                let transform = SourceTransform {
                    device_rotation: Rotation::Deg0,
                    user_rotation,
                    fit,
                    background_rgb: [255, 255, 255],
                };
                let (_norm, res) = dither_image_bytes(
                    &input.encoded_image,
                    panel_w,
                    panel_h,
                    transform,
                    DecodeLimits::default(),
                    &palette,
                    &settings,
                )
                .map_err(|e| format!("{e:?}"))?;
                res
            } else {
                let expected_rgba = usize::from(panel_w) * usize::from(panel_h) * 4;
                let rgba = if input.rgba.is_empty() {
                    synthetic_panel_rgba(panel_w, panel_h)
                } else if input.rgba.len() == expected_rgba {
                    input.rgba
                } else {
                    return Err(format!(
                        "invalid rgba length {}, expected {expected_rgba}",
                        input.rgba.len()
                    ));
                };
                dither_rgba(panel_w, panel_h, &rgba, &palette, &settings)
                    .map_err(|e| e.to_string())?
            };
            Ok(IndexedFrame {
                width: rendered.width,
                height: rendered.height,
                scheme: rendered.scheme,
                layout: FrameLayout::default(),
                pixels: rendered.canonical_pixels,
            })
        })();
        let mut guard = bg.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = Some(res);
        if let Some(w) = guard.1.take() {
            w.wake();
        }
    });
    DitherTask {
        panel_w,
        panel_h,
        scheme,
        palette_sha256,
        shared,
    }
}

struct ProbeOutput {
    coord: Coordinator<MemoryStorage>,
    dev: DeviceId,
    caller: CallerId,
    clock: WallAsyncClock,
    snap: od_host::coordinator::types::DeviceSnapshot,
    config_read_ok: bool,
}

enum ProbeResult {
    Completed(Box<ProbeOutput>),
    Cancelled,
}

fn begin_ble_session(
    channel_id: u64,
    job_id: u64,
    device_key: &str,
    initial_stage: Option<&str>,
) -> Result<u64, String> {
    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
    if hub.active_devices.contains_key(device_key) {
        return Err(format!("BLE session already in progress for {device_key}"));
    }
    hub.next_session_id += 1;
    let sid = hub.next_session_id;
    let stale_ids: Vec<u64> = hub
        .connections
        .iter()
        .filter(|(_, c)| c.device_key == device_key)
        .map(|(id, _)| *id)
        .collect();
    for id in stale_ids {
        if let Some(mut conn) = hub.connections.remove(&id) {
            if let Some(mut sess) = conn.session.take() {
                let _ = sess.retire("superseded_by_new_session");
            }
        }
    }
    hub.sessions.insert(
        sid,
        BleSessionState::new(channel_id, job_id, device_key.to_owned()),
    );
    hub.active_devices.insert(device_key.to_owned(), sid);
    if let Some(stage) = initial_stage {
        hub.emit_session_progress(sid, stage, 0.05, 0, 0, 0);
    }
    Ok(sid)
}

async fn run_probe_phase(
    device_key: &str,
    panel_hint: Option<(u16, u16)>,
    transport: &mut BridgedBleTransport,
    cancel_flag: &AtomicBool,
) -> Result<ProbeResult, String> {
    let mut clock = WallAsyncClock::new();
    let cfg = BLE_TIMEOUT_BUDGET.coordinator_config();
    let mut coord = Coordinator::new(cfg, MemoryStorage::default());
    let dev = coord
        .ingest_discovery_at(
            clock.now_ms(),
            DiscoveryObservation {
                route_kind: RouteKind::Ble {
                    peripheral_id: device_key.to_owned(),
                    address: None,
                },
                route_caps: RouteCapabilities {
                    max_payload: 244,
                    supports_encryption: true,
                    ..RouteCapabilities::default()
                },
                display_name: Some(device_key.to_owned()),
                hardware_key: Some(HardwareKey::Serial(device_key.to_owned())),
                target_hint: None,
                panel_hint,
                payload: DiscoveryPayload::None,
            },
        )
        .map_err(|e| format!("ble discovery failed: {e:?}"))?;

    let mut auth = FakeAuthenticator::always_succeed(None);
    let caller = CallerId::new("od-bridge-ble");
    let ident_job = coord
        .submit_job(
            clock.now_ms(),
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadIdent,
        )
        .map_err(|e| format!("ReadIdent submit failed: {e:?}"))?;
    let cfg_job = coord
        .submit_job(
            clock.now_ms(),
            caller.clone(),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .map_err(|e| format!("ReadConfig submit failed: {e:?}"))?;

    let mut ident_done: Option<TerminalOutcome> = None;
    let mut cfg_done: Option<TerminalOutcome> = None;
    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            let _ = ble_retire_all("cancelled_during_probe".to_owned());
            return Ok(ProbeResult::Cancelled);
        }
        let now_ms = clock.now_ms();
        let eff = coord.poll(now_ms, &mut auth);
        if !eff.is_empty() {
            transport.dispatch(eff, now_ms).await;
        }
        if ident_done.is_none() {
            if let od_host::coordinator::types::ResultLookup::Completed(out) =
                coord.lookup_result(now_ms, &caller, ident_job)
            {
                let connect_failed = matches!(
                    out,
                    TerminalOutcome::TimedOut {
                        phase: TimeoutPhase::Connect,
                        ..
                    } | TerminalOutcome::Failed {
                        reason: FailureReason::Transport(_),
                        ..
                    }
                );
                if connect_failed {
                    let _ = coord.cancel_job(now_ms, &caller, cfg_job);
                    return Err(format!("BLE connect failed: {out:?}"));
                }
                ident_done = Some(out);
            }
        }
        if cfg_done.is_none() {
            if let od_host::coordinator::types::ResultLookup::Completed(out) =
                coord.lookup_result(now_ms, &caller, cfg_job)
            {
                cfg_done = Some(out);
            }
        }
        if let (Some(_), Some(_)) = (&ident_done, &cfg_done) {
            break;
        }
        let deadline = coord.next_deadline();
        match select2(
            transport.next_event(),
            deadline.map(|d| clock.sleep_until(d)),
        )
        .await
        {
            Select2::First(Some(ev)) => {
                let ev_ms = clock.now_ms();
                let more = coord.handle_event(ev_ms, ev, &mut auth);
                if !more.is_empty() {
                    transport.dispatch(more, ev_ms).await;
                }
            }
            Select2::First(None) => return Err("BLE transport closed during probe".to_owned()),
            Select2::Second(()) => {}
        }
    }

    let snap = coord
        .snapshot()
        .devices
        .into_iter()
        .find(|d| d.device_id == dev)
        .ok_or_else(|| "probed device missing from coordinator".to_string())?;
    let config_read_ok = matches!(cfg_done, Some(TerminalOutcome::Completed(_)));
    Ok(ProbeResult::Completed(Box::new(ProbeOutput {
        coord,
        dev,
        caller,
        clock,
        snap,
        config_read_ok,
    })))
}

async fn disconnect_active_connection(
    transport: &mut BridgedBleTransport,
    session_guard: &mut BleSessionGuard,
    conn_id: u64,
) {
    session_guard.disarm_disconnect();
    let conn_info = {
        bridge_hub()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .connections
            .get(&conn_id)
            .map(|c| (c.device_id, c.handle, c.generation))
    };
    if let Some(conn) = conn_info {
        transport
            .dispatch(
                vec![CoordinatorEffect::Disconnect {
                    device_id: conn.0,
                    handle: conn.1,
                    generation: conn.2,
                }],
                0,
            )
            .await;
    }
}

pub(crate) fn is_write_start_op(op: u32) -> bool {
    matches!(
        op,
        wire::CMD_DIRECT_WRITE_START
            | wire::CMD_PARTIAL_WRITE_START
            | wire::CMD_PIPE_WRITE_START
            | wire::CMD_DRIVE_WRITE_START
    )
}

pub(crate) fn wire_data_header_len(op: u32) -> usize {
    match op {
        // Pipe data frame: [0x00, CMD_PIPE_WRITE_DATA (0x81), seq, payload...]
        wire::CMD_PIPE_WRITE_DATA => 3,
        // Direct data frame: [0x00, CMD_DIRECT_WRITE_DATA (0x71), payload...]
        wire::CMD_DIRECT_WRITE_DATA => 2,
        _ => 0,
    }
}

pub(crate) fn resolve_probed_scheme(
    snap: &od_host::coordinator::types::DeviceSnapshot,
    fallback_wire: u8,
) -> ColorScheme {
    snap.drive_capabilities
        .as_ref()
        .and_then(|d| ColorScheme::from_display_config(d.color_scheme()))
        .unwrap_or_else(|| {
            if snap.transfer_capabilities.is_1bpp {
                ColorScheme::Mono1Bpp
            } else {
                ColorScheme::from_display_config(fallback_wire).unwrap_or(ColorScheme::Mono1Bpp)
            }
        })
}

pub(crate) fn mode_requires_old_and_new_planes(
    snap_opt: Option<&od_host::coordinator::types::DeviceSnapshot>,
    drive_mode: Option<u8>,
) -> bool {
    let Some(mode_idx) = drive_mode else {
        return false;
    };
    snap_opt.is_some_and(|snap| {
        snap.drive_modes
            .iter()
            .any(|m| m.mode_index == mode_idx && m.requires_old_and_new_planes)
    })
}

async fn await_ble_upload_job(
    session_id: u64,
    display: &Display,
    job: od_host::update::UpdateJob,
    cancel_flag: &AtomicBool,
) -> Result<od_host::update::UpdateOutcome, UpdateError> {
    loop {
        let new_events = display.drain_events();
        if !new_events.is_empty() {
            let mut latest_progress: Option<(u64, u64)> = None;
            for ev in &new_events {
                if let od_host::update::UpdateEventKind::Progress {
                    completed,
                    total: Some(total_bytes),
                    ..
                } = ev.kind
                {
                    if total_bytes > 0 {
                        latest_progress = Some((completed, total_bytes));
                    }
                }
            }
            if let Some((completed, total_bytes)) = latest_progress {
                let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
                let emit = if let Some(sess) = hub.sessions.get_mut(&session_id) {
                    sess.expected_total_bytes = total_bytes;
                    if sess.metrics.end_ack_us.is_none() {
                        let acked = sess
                            .wire_payload_bytes_acked
                            .max(completed)
                            .min(total_bytes);
                        sess.wire_payload_bytes_acked = acked;
                        let sent = sess.wire_payload_bytes_sent.max(acked).min(total_bytes);
                        let acked_ratio = (acked as f64 / total_bytes as f64).clamp(0.0, 1.0);
                        Some((
                            UPLOAD_PROGRESS_START + acked_ratio * UPLOAD_PROGRESS_SPAN,
                            sent,
                            acked,
                            total_bytes,
                        ))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((frac, sent, acked, total)) = emit {
                    hub.emit_session_progress(session_id, "uploading", frac, sent, acked, total);
                }
            }
        }
        if cancel_flag.load(Ordering::SeqCst) {
            let _ = display.cancel(job).await;
            return Err(UpdateError::Cancelled);
        }
        match select2(
            display.wait_outcome(job),
            Some(WallAsyncClock::new().sleep_until(60)),
        )
        .await
        {
            Select2::First(out) => return out,
            Select2::Second(()) => {}
        }
    }
}

pub(crate) enum BridgeUploadPlan {
    PartialWithFallback {
        etag: u32,
        before: IndexedFrame,
        supports_partial: bool,
    },
    Single {
        kind: UpdateKind,
        drive_mode: Option<u8>,
        establish_baseline: bool,
    },
}

pub(crate) fn plan_bridge_upload(
    device_key: &str,
    snap_opt: Option<&od_host::coordinator::types::DeviceSnapshot>,
    kind: UpdateKind,
    frame: &IndexedFrame,
    resolved_drive_mode: Option<u8>,
) -> BridgeUploadPlan {
    let is_diff_partial_mode = mode_requires_old_and_new_planes(snap_opt, resolved_drive_mode);
    let wants_partial = is_diff_partial_mode || kind == UpdateKind::Partial;
    let supports_partial = snap_opt.is_some_and(|s| s.transfer_capabilities.supports_partial);

    if wants_partial {
        if supports_partial {
            let baseline = bridge_hub()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .lookup_partial_baseline(device_key, frame);
            if let Some((etag, before)) = baseline {
                return BridgeUploadPlan::PartialWithFallback {
                    etag,
                    before,
                    supports_partial,
                };
            }
        }
        return BridgeUploadPlan::Single {
            kind: UpdateKind::Full,
            drive_mode: None,
            establish_baseline: supports_partial && frame.scheme == ColorScheme::Mono1Bpp,
        };
    }

    BridgeUploadPlan::Single {
        kind,
        drive_mode: resolved_drive_mode,
        establish_baseline: kind == UpdateKind::Full
            && resolved_drive_mode.is_none()
            && frame.scheme == ColorScheme::Mono1Bpp
            && supports_partial,
    }
}

pub(crate) fn resolve_upload_scheme_and_mode(
    snap_opt: Option<&od_host::coordinator::types::DeviceSnapshot>,
    probed_scheme: ColorScheme,
    requested_color_scheme_wire: u8,
    requested_drive_mode: Option<u8>,
) -> Result<(ColorScheme, Option<u8>), String> {
    if let Some(mode_idx) = requested_drive_mode {
        if let Some(snap) = snap_opt {
            let mode = snap
                .drive_modes
                .iter()
                .find(|m| m.mode_index == mode_idx)
                .ok_or_else(|| format!("drive mode {mode_idx} not advertised by tag"))?;
            if mode.passes > 1 {
                return Err(format!(
                    "multi-pass drive mode '{}' ({} passes) is not yet supported",
                    mode.name, mode.passes
                ));
            }
            let mode_scheme =
                ColorScheme::from_display_config(mode.color_scheme).ok_or_else(|| {
                    format!(
                        "drive mode '{}' uses unsupported color scheme {}",
                        mode.name, mode.color_scheme
                    )
                })?;
            Ok((mode_scheme, Some(mode_idx)))
        } else {
            let s = ColorScheme::from_display_config(requested_color_scheme_wire)
                .unwrap_or(probed_scheme);
            Ok((s, Some(mode_idx)))
        }
    } else {
        let scheme = if requested_color_scheme_wire == 0xFF {
            probed_scheme
        } else {
            ColorScheme::from_display_config(requested_color_scheme_wire).unwrap_or(probed_scheme)
        };
        let mode_idx = if scheme != probed_scheme {
            if let Some(snap) = snap_opt {
                let found = snap
                    .drive_modes
                    .iter()
                    .find(|m| m.color_scheme == scheme as u8 && m.passes == 1)
                    .map(|m| m.mode_index);
                if found.is_none() && !snap.drive_modes.is_empty() {
                    return Err(format!(
                        "tag does not advertise a single-pass drive mode for color scheme {}",
                        scheme as u8
                    ));
                }
                found
            } else {
                None
            }
        } else {
            None
        };
        Ok((scheme, mode_idx))
    }
}

pub(crate) fn build_probed_tag_config(
    device_key: &str,
    config_read_ok: bool,
    panel_width: u16,
    panel_height: u16,
    probed_scheme: ColorScheme,
    snap: &od_host::coordinator::types::DeviceSnapshot,
) -> BleProbedTagConfig {
    let drive_modes = snap
        .drive_modes
        .iter()
        .map(|m| BleDriveMode {
            mode_index: m.mode_index,
            name: m.name.clone(),
            color_scheme_wire: m.color_scheme,
            passes: m.passes,
            supported: m.passes == 1 && ColorScheme::from_display_config(m.color_scheme).is_some(),
        })
        .collect();
    let meta = snap.config_metadata.as_ref();
    BleProbedTagConfig {
        device_key: device_key.to_owned(),
        config_read_ok,
        panel_width,
        panel_height,
        color_scheme_wire: probed_scheme as u8,
        has_calibration: !snap.calibrations.is_empty(),
        drive_modes,
        friendly_name: meta.and_then(|m| m.friendly_name.clone()),
        model_name: meta.and_then(|m| m.model_name.clone()),
        manufacturer_name: meta.and_then(|m| m.manufacturer_name.clone()),
        device_location: meta.and_then(|m| m.device_location.clone()),
        active_width_mm: meta.map_or(0, |m| m.active_width_mm),
        active_height_mm: meta.map_or(0, |m| m.active_height_mm),
        screen_diagonal_tenths_inch: meta.map_or(0, |m| m.screen_diagonal_tenths_inch),
        display_count: meta.map_or(0, |m| m.display_count),
    }
}

pub fn ble_get_cached_tag_config(device_key: String) -> Option<BleProbedTagConfig> {
    bridge_hub()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .known_configs
        .get(&device_key)
        .cloned()
}

pub(crate) fn remap_gray4_pixels(pixels: &mut [u8], target_map: [u8; 4]) {
    const INV_DEFAULT: [u8; 4] = [3, 1, 2, 0];
    for p in pixels.iter_mut() {
        let code = target_map[usize::from(*p & 0x03)];
        *p = INV_DEFAULT[usize::from(code & 0x03)];
    }
}

/// Connects to a BLE tag, runs `ReadIdent` + `ReadConfig`, caches panel and
/// calibration metadata in `BridgeHub`, and disconnects cleanly.
pub async fn ble_probe_tag(
    channel_id: u64,
    job_id: u64,
    device_key: String,
    cancel_flag: Arc<AtomicBool>,
) -> Result<BleProbedTagConfig, String> {
    let session_id = begin_ble_session(channel_id, job_id, &device_key, None)?;
    let mut transport = BridgedBleTransport::new(session_id, channel_id, device_key.clone());
    let mut session_guard = BleSessionGuard::new(session_id, Arc::clone(&transport.active_conn_id));

    let ProbeOutput {
        snap,
        config_read_ok,
        ..
    } = match run_probe_phase(&device_key, None, &mut transport, &cancel_flag).await? {
        ProbeResult::Completed(out) => *out,
        ProbeResult::Cancelled => return Err("probe cancelled".to_owned()),
    };

    let (panel_w, panel_h) = snap.panel.unwrap_or((0, 0));
    let probed_scheme = resolve_probed_scheme(&snap, 0xFF);
    let probed_cfg = build_probed_tag_config(
        &device_key,
        config_read_ok,
        panel_w,
        panel_h,
        probed_scheme,
        &snap,
    );

    if panel_w > 0 && panel_h > 0 {
        let palette = resolve_device_palette(&device_key, probed_scheme, None, &snap.calibrations)?;
        let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
        hub.known_panels
            .insert(device_key.clone(), (panel_w, panel_h, probed_scheme));
        hub.known_palettes
            .insert((device_key.clone(), probed_scheme as u8, None), palette);
        hub.known_configs.insert(device_key, probed_cfg.clone());
    }

    let (conn_id, _, _, _) = transport.current_conn_limits();
    disconnect_active_connection(&mut transport, &mut session_guard, conn_id).await;

    Ok(probed_cfg)
}

/// Runs a full `OD-31` + `OD-104` BLE session over [`BridgedBleTransport`]:
/// `ReadIdent` + `ReadConfig`, panel/capability resolution, dithering or fixture load,
/// compressed/pipelined upload, refresh confirmation, and clean disconnect.
pub async fn ble_run_upload_session(
    req: BleUploadSessionRequest,
    cancel_flag: Arc<AtomicBool>,
) -> Result<BleSessionReport, String> {
    let session_id = begin_ble_session(
        req.channel_id,
        req.job_id,
        &req.device_key,
        Some("connecting"),
    )?;
    let mut transport =
        BridgedBleTransport::new(session_id, req.channel_id, req.device_key.clone());
    let spec_dither = if req.fixture_name.is_none() {
        let hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
        let dims = if req.width > 0 && req.height > 0 {
            let cached = hub.known_panels.get(&req.device_key).copied();
            let scheme = if req.color_scheme_wire == 0xFF {
                cached.map(|c| c.2).unwrap_or(ColorScheme::Mono1Bpp)
            } else {
                ColorScheme::from_display_config(req.color_scheme_wire)
                    .unwrap_or(ColorScheme::Mono1Bpp)
            };
            Some((req.width, req.height, scheme))
        } else {
            hub.known_panels.get(&req.device_key).copied()
        };
        dims.and_then(|(w, h, scheme)| {
            let pal = hub
                .known_palettes
                .get(&(req.device_key.clone(), scheme as u8, req.drive_mode))
                .cloned()
                .or_else(|| DisplayPalette::builtin(scheme).ok())?;
            Some((w, h, scheme, pal))
        })
    } else {
        None
    };
    let mut session_guard = BleSessionGuard::new(session_id, Arc::clone(&transport.active_conn_id));
    // Overlap photo dithering on a worker thread while BLE connect + ReadConfig run.
    let mut speculative_task = spec_dither.map(|(w, h, scheme, palette)| {
        spawn_dither_task(
            w,
            h,
            scheme,
            palette,
            DitherInput {
                rgba: req.rgba.clone(),
                encoded_image: req.encoded_image.clone(),
                rotation_deg: req.rotation_deg,
                fit_mode: req.fit_mode.clone(),
                contrast: req.contrast,
                auto_contrast: req.auto_contrast,
                algorithm: req.algorithm.clone(),
            },
        )
    });
    let panel_hint = (req.width > 0 && req.height > 0).then_some((req.width, req.height));
    let ProbeOutput {
        coord,
        dev,
        caller,
        clock,
        snap,
        config_read_ok,
    } = match run_probe_phase(&req.device_key, panel_hint, &mut transport, &cancel_flag).await? {
        ProbeResult::Completed(out) => *out,
        ProbeResult::Cancelled => {
            return Ok(cancelled_ble_report(&req, &transport, false, 0, 0, 0, 0));
        }
    };

    let (panel_w, panel_h) = snap.panel.unwrap_or((req.width, req.height));
    let probed_scheme = resolve_probed_scheme(&snap, req.color_scheme_wire);
    let (scheme, resolved_drive_mode) = resolve_upload_scheme_and_mode(
        Some(&snap),
        probed_scheme,
        req.color_scheme_wire,
        req.drive_mode,
    )?;
    if panel_w > 0 && panel_h > 0 {
        let probed_cfg = build_probed_tag_config(
            &req.device_key,
            config_read_ok,
            panel_w,
            panel_h,
            probed_scheme,
            &snap,
        );
        let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
        hub.known_configs.insert(req.device_key.clone(), probed_cfg);
        if let Some(sess) = hub.sessions.get_mut(&session_id) {
            sess.active_panel_width = panel_w;
            sess.active_panel_height = panel_h;
            sess.active_color_scheme_wire = scheme as u8;
        }
        hub.emit_session_progress(session_id, "probing", 0.20, 0, 0, 0);
    }
    let (conn_id, att_mtu, max_write_value, max_write_nr_value) = transport.current_conn_limits();

    let mut frame = if let Some(name) = req.fixture_name.as_deref() {
        load_named_fixture(name)?
    } else {
        if panel_w == 0 || panel_h == 0 {
            return Err("panel dimensions unknown after ReadConfig".to_owned());
        }
        let palette = resolve_device_palette(
            &req.device_key,
            scheme,
            resolved_drive_mode,
            &snap.calibrations,
        )?;
        let palette_sha256 = palette.provenance().sha256;
        {
            let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
            hub.known_panels
                .insert(req.device_key.clone(), (panel_w, panel_h, probed_scheme));
            hub.known_palettes.insert(
                (req.device_key.clone(), scheme as u8, resolved_drive_mode),
                palette.clone(),
            );
        }
        let task = match speculative_task.take() {
            Some(t) if t.matches(panel_w, panel_h, scheme, palette_sha256) => {
                if !t.is_finished() {
                    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
                    hub.emit_session_progress(session_id, "dithering", 0.22, 0, 0, 0);
                }
                t
            }
            _ => {
                {
                    let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
                    hub.emit_session_progress(session_id, "dithering", 0.22, 0, 0, 0);
                }
                spawn_dither_task(
                    panel_w,
                    panel_h,
                    scheme,
                    palette,
                    DitherInput {
                        rgba: req.rgba.clone(),
                        encoded_image: req.encoded_image.clone(),
                        rotation_deg: req.rotation_deg,
                        fit_mode: req.fit_mode.clone(),
                        contrast: req.contrast,
                        auto_contrast: req.auto_contrast,
                        algorithm: req.algorithm.clone(),
                    },
                )
            }
        };
        task.wait().await?
    };
    if req.fixture_name.is_none() && frame.scheme == ColorScheme::Gray4Bpp2 {
        if let Some(target_map) = snap.gray4_code_map {
            remap_gray4_pixels(&mut frame.pixels, target_map);
        }
    }

    let raw_bytes = frame
        .scheme
        .required_len(frame.width, frame.height)
        .map_err(|e| format!("invalid frame dimensions: {e:?}"))? as u64;
    let kind = match req.refresh_mode.as_str() {
        "fast" => UpdateKind::Fast,
        "partial" => UpdateKind::Partial,
        _ => UpdateKind::Full,
    };

    let upload_plan = plan_bridge_upload(
        &req.device_key,
        Some(&snap),
        kind,
        &frame,
        resolved_drive_mode,
    );

    transport.reset_attempt_metrics();
    {
        let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = hub.sessions.get_mut(&session_id) {
            sess.job_id = req.job_id;
            sess.expected_total_bytes = 0;
            sess.reset_wire_payload_for_start();
        }
        hub.emit_session_progress(session_id, "uploading", 0.25, 0, 0, 0);
    }
    let (display, mut driver) = Display::new(
        dev,
        caller,
        coord,
        FakeAuthenticator::always_succeed(None),
        transport.clone(),
        clock,
    );
    if let BridgeUploadPlan::PartialWithFallback {
        etag, ref before, ..
    } = upload_plan
    {
        driver.seed_verified_baseline(etag, before.clone());
    }

    let update_res = match select2(
        driver.run(),
        Some(async {
            match upload_plan {
                BridgeUploadPlan::PartialWithFallback {
                    ref before,
                    supports_partial,
                    ..
                } => {
                    let partial_res = match Diff::between(before, &frame) {
                        Ok(diff) => match display
                            .submit(UpdateKind::Partial, diff, UpdateOptions::default())
                            .await
                        {
                            Ok(job) => {
                                await_ble_upload_job(session_id, &display, job, &cancel_flag).await
                            }
                            Err(e) => Err(e),
                        },
                        Err(e) => Err(e),
                    };
                    match partial_res {
                        Ok(out) => Ok(out),
                        Err(UpdateError::Cancelled) => Err(UpdateError::Cancelled),
                        Err(_) => {
                            bridge_hub()
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .invalidate_baseline(&req.device_key);
                            let job = display
                                .submit(
                                    UpdateKind::Full,
                                    &frame,
                                    UpdateOptions {
                                        establish_baseline: supports_partial,
                                        ..UpdateOptions::default()
                                    },
                                )
                                .await?;
                            await_ble_upload_job(session_id, &display, job, &cancel_flag).await
                        }
                    }
                }
                BridgeUploadPlan::Single {
                    kind,
                    drive_mode,
                    establish_baseline,
                } => {
                    let job = display
                        .submit(
                            kind,
                            &frame,
                            UpdateOptions {
                                drive_mode,
                                establish_baseline,
                                ..UpdateOptions::default()
                            },
                        )
                        .await?;
                    await_ble_upload_job(session_id, &display, job, &cancel_flag).await
                }
            }
        }),
    )
    .await
    {
        Select2::First(()) => Err(UpdateError::Transport("driver exited".to_owned())),
        Select2::Second(res) => res,
    };

    // Cleanly disconnect the physical/bridged link after the session completes.
    disconnect_active_connection(&mut transport, &mut session_guard, conn_id).await;

    let actually_compressed = {
        bridge_hub()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sessions
            .get(&session_id)
            .map(|s| s.actually_compressed)
            .unwrap_or(false)
    };
    let metrics = transport.metrics_snapshot();
    let transfer_us = metrics
        .first_write_us
        .zip(metrics.end_ack_us)
        .and_then(|(a, b)| b.checked_sub(a))
        .unwrap_or(0);
    let refresh_us = metrics
        .end_ack_us
        .zip(metrics.refresh_us)
        .and_then(|(a, b)| b.checked_sub(a))
        .unwrap_or(0);
    let e2e_us = metrics.refresh_us.or(metrics.end_ack_us).unwrap_or(0);

    match update_res {
        Ok(out) => {
            {
                let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
                hub.record_upload_outcome(&req.device_key, &frame, &out);
                hub.emit_session_terminal_progress(session_id, "completed", raw_bytes);
            }
            Ok(BleSessionReport {
                job_id: req.job_id,
                connection_id: conn_id,
                device_key: req.device_key,
                simulated: req.simulated,
                att_mtu,
                max_write_value,
                max_write_nr_value,
                config_read_ok,
                panel_width: frame.width,
                panel_height: frame.height,
                color_scheme_wire: frame.scheme as u8,
                compressed_upload: actually_compressed,
                outcome: "completed".to_owned(),
                writes: metrics.image_writes as u64,
                retransmissions: u64::from(out.retransmissions),
                raw_bytes,
                encoded_bytes: metrics.encoded_bytes as u64,
                transfer_us,
                refresh_us,
                e2e_us,
                error: None,
            })
        }
        Err(UpdateError::Cancelled) => {
            {
                let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
                hub.emit_session_terminal_progress(session_id, "cancelled", raw_bytes);
            }
            Ok(cancelled_ble_report(
                &req,
                &transport,
                config_read_ok,
                frame.width,
                frame.height,
                frame.scheme as u8,
                raw_bytes,
            ))
        }
        Err(err) => {
            {
                let mut hub = bridge_hub().lock().unwrap_or_else(|e| e.into_inner());
                hub.emit_session_terminal_progress(session_id, "error", raw_bytes);
            }
            let last_ops: Vec<String> = metrics
                .command_trace
                .iter()
                .rev()
                .take(4)
                .rev()
                .map(|ev| format!("{}:{}({}B)", ev.dir, ev.label, ev.bytes))
                .collect();
            let detail = if last_ops.is_empty() {
                format!("{err:?}")
            } else {
                format!(
                    "{err:?} (writes={}, trace=[{}])",
                    metrics.image_writes,
                    last_ops.join(" -> ")
                )
            };
            Ok(BleSessionReport {
                job_id: req.job_id,
                connection_id: conn_id,
                device_key: req.device_key,
                simulated: req.simulated,
                att_mtu,
                max_write_value,
                max_write_nr_value,
                config_read_ok,
                panel_width: frame.width,
                panel_height: frame.height,
                color_scheme_wire: frame.scheme as u8,
                compressed_upload: actually_compressed,
                outcome: "error".to_owned(),
                writes: metrics.image_writes as u64,
                retransmissions: 0,
                raw_bytes,
                encoded_bytes: metrics.encoded_bytes as u64,
                transfer_us,
                refresh_us,
                e2e_us,
                error: Some(detail),
            })
        }
    }
}

fn cancelled_ble_report(
    req: &BleUploadSessionRequest,
    transport: &BridgedBleTransport,
    config_read_ok: bool,
    panel_width: u16,
    panel_height: u16,
    color_scheme_wire: u8,
    raw_bytes: u64,
) -> BleSessionReport {
    let (connection_id, att_mtu, max_write_value, max_write_nr_value) =
        transport.current_conn_limits();
    let actually_compressed = {
        bridge_hub()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sessions
            .get(&transport.session_id)
            .map(|s| s.actually_compressed)
            .unwrap_or(false)
    };
    let metrics = transport.metrics_snapshot();
    BleSessionReport {
        job_id: req.job_id,
        connection_id,
        device_key: req.device_key.clone(),
        simulated: req.simulated,
        att_mtu,
        max_write_value,
        max_write_nr_value,
        config_read_ok,
        panel_width,
        panel_height,
        color_scheme_wire,
        compressed_upload: actually_compressed,
        outcome: "cancelled".to_owned(),
        writes: metrics.image_writes as u64,
        retransmissions: 0,
        raw_bytes,
        encoded_bytes: metrics.encoded_bytes as u64,
        transfer_us: 0,
        refresh_us: 0,
        e2e_us: 0,
        error: None,
    }
}

fn synthetic_panel_rgba(width: u16, height: u16) -> Vec<u8> {
    let w = usize::from(width);
    let h = usize::from(height);
    let mut out = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let luma = if w > 1 {
                ((x * 255) / (w - 1)) as u8
            } else {
                128
            };
            let stripe = if (x + y) % 16 < 4 { 24u8 } else { 0u8 };
            out.extend_from_slice(&[
                luma.saturating_sub(stripe),
                luma.saturating_sub(stripe / 2),
                luma,
                255,
            ]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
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
    use od_proto::identity::MANUFACTURER_ID;

    #[test]
    fn ble_advertisement_normalization_handles_missing_uuid_duplicates_and_stale_gen() {
        let g1 = ble_scan_start();
        // Missing 0x2446 service UUID, but has 0x2446 manufacturer data.
        let r1 = ble_ingest_advertisement(BleAdvInput {
            scan_generation: g1,
            device_key: "AA:BB:CC:DD:EE:01".to_owned(),
            local_name: Some("OpenDisplay".to_owned()),
            service_uuids_16: vec![],
            manufacturer_entries: vec![BleMsdEntry {
                company_id: MANUFACTURER_ID,
                payload: vec![0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07],
            }],
            mac_hint: None,
            rssi: Some(-55),
        });
        assert!(r1.accepted);
        assert_eq!(r1.status, "ok");

        // Duplicate observation on same device_key updates without creating a second entry.
        let r2 = ble_ingest_advertisement(BleAdvInput {
            scan_generation: g1,
            device_key: "AA:BB:CC:DD:EE:01".to_owned(),
            local_name: Some("OpenDisplay-X4".to_owned()),
            service_uuids_16: vec![OPENDISPLAY_SERVICE_UUID_16],
            manufacturer_entries: vec![],
            mac_hint: None,
            rssi: Some(-48),
        });
        assert!(r2.accepted);
        assert_eq!(ble_list_discovered_tags().len(), 1);
        assert_eq!(ble_list_discovered_tags()[0].rssi, Some(-48));

        // Stop scan -> stale generation is rejected.
        ble_scan_stop(g1);
        let r3 = ble_ingest_advertisement(BleAdvInput {
            scan_generation: g1,
            device_key: "AA:BB:CC:DD:EE:02".to_owned(),
            local_name: None,
            service_uuids_16: vec![OPENDISPLAY_SERVICE_UUID_16],
            manufacturer_entries: vec![],
            mac_hint: None,
            rssi: None,
        });
        assert!(!r3.accepted);
        assert_eq!(r3.status, "stale_generation");
    }

    static TEST_HUB_LOCK: Mutex<()> = Mutex::new(());

    fn install_sim_device_handler(
        panel_width: u16,
        panel_height: u16,
        color_scheme: u8,
    ) -> (Arc<Mutex<u64>>, Arc<Mutex<u64>>) {
        install_sim_device_handler_for(0, panel_width, panel_height, color_scheme)
    }

    fn install_sim_device_handler_for(
        channel_id: u64,
        panel_width: u16,
        panel_height: u16,
        color_scheme: u8,
    ) -> (Arc<Mutex<u64>>, Arc<Mutex<u64>>) {
        let rx = Arc::new(Mutex::new(
            DirectReceiver::new(DirectReceiverConfig {
                panel_width,
                panel_height,
                expected_frame_bytes: 6,
                supports_compression: true,
                supports_partial: false,
                is_1bpp: color_scheme == 0,
                initial_etag: None,
            })
            .unwrap(),
        ));
        let pipe_rx = Arc::new(Mutex::new(
            PipeReceiver::new(PipeReceiverConfig {
                panel_width,
                panel_height,
                expected_frame_bytes: 6,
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
        let test_inflater = Arc::new(Mutex::new(TestZlibInflater::default()));
        let active_sub = Arc::new(Mutex::new(0u64));
        let active_conn = Arc::new(Mutex::new(0u64));
        let sub_clone = Arc::clone(&active_sub);
        let conn_clone = Arc::clone(&active_conn);

        set_test_command_handler_for(channel_id, move |cmd| {
            let rx = Arc::clone(&rx);
            let pipe_rx = Arc::clone(&pipe_rx);
            let reorder_buf = Arc::clone(&pipe_reorder);
            let inflater_ref = Arc::clone(&test_inflater);
            let sub_ref = Arc::clone(&sub_clone);
            let conn_ref = Arc::clone(&conn_clone);
            std::thread::spawn(move || match cmd.kind.as_str() {
                "connect" => {
                    *conn_ref.lock().unwrap() = cmd.connection_id;
                    assert!(ble_on_connected(cmd.connection_id));
                }
                "disconnect" => {
                    rx.lock().unwrap().reset();
                    pipe_rx.lock().unwrap().reset();
                }
                "discover_and_subscribe" => {
                    *sub_ref.lock().unwrap() = cmd.subscription_id;
                    let limits = ble_on_gatt_ready(
                        cmd.connection_id,
                        cmd.subscription_id,
                        true,
                        true,
                        true,
                        Some(247),
                        None,
                        None,
                    )
                    .unwrap();
                    assert_eq!(limits.max_write_value, 244);
                }
                "write" => {
                    let sub_id = *sub_ref.lock().unwrap();
                    let op = cmd.data.get(1).copied().map(u32::from).unwrap_or(0);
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
                        assert!(ble_on_notification(cmd.connection_id, sub_id, ident));
                        assert!(ble_on_write_complete(
                            cmd.connection_id,
                            cmd.write_token,
                            None
                        ));
                        return;
                    }
                    if op == wire::CMD_CONFIG_READ {
                        let mut disp = od_proto::generated::tlv_schema::DisplayConfig::zeroed();
                        disp.set_pixel_width(panel_width);
                        disp.set_pixel_height(panel_height);
                        disp.set_color_scheme(color_scheme);
                        disp.set_transmission_modes(0);
                        let mut body = vec![0u8, 0u8, 1u8, 0u8, 0x20u8];
                        body.extend_from_slice(disp.as_bytes());
                        let total_len = (body.len() + 2) as u16;
                        body[0..2].copy_from_slice(&total_len.to_le_bytes());
                        let crc = od_proto::config::config_crc(&body).unwrap();
                        body.extend_from_slice(&crc.to_le_bytes());
                        let mut cfg = vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0];
                        cfg.extend_from_slice(&total_len.to_le_bytes());
                        cfg.extend_from_slice(&body);
                        assert!(ble_on_notification(cmd.connection_id, sub_id, cfg));
                        assert!(ble_on_write_complete(
                            cmd.connection_id,
                            cmd.write_token,
                            None
                        ));
                        return;
                    }
                    let mut reply = [0u8; 16];
                    if matches!(
                        op,
                        wire::CMD_PIPE_WRITE_START
                            | wire::CMD_PIPE_WRITE_DATA
                            | wire::CMD_PIPE_WRITE_END
                    ) {
                        let mut pipe_guard = pipe_rx.lock().unwrap();
                        let mut reorder = reorder_buf.lock().unwrap();
                        let mut inflater = inflater_ref.lock().unwrap();
                        if let Ok(res) = pipe_guard.handle_frame(
                            &cmd.data,
                            &mut *inflater,
                            &mut reorder,
                            &mut reply,
                            |_, _| Ok::<(), ()>(()),
                        ) {
                            if res.reply_len > 0 {
                                assert!(ble_on_notification(
                                    cmd.connection_id,
                                    sub_id,
                                    reply[..res.reply_len].to_vec(),
                                ));
                            }
                            if matches!(
                                res.event,
                                PipeReceiveEvent::AutoCommitRefreshRequested
                                    | PipeReceiveEvent::RefreshRequested { .. }
                            ) {
                                if let Ok(fin) = pipe_guard.complete_refresh(true, &mut reply) {
                                    assert!(ble_on_notification(
                                        cmd.connection_id,
                                        sub_id,
                                        reply[..fin.reply_len].to_vec(),
                                    ));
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
                                assert!(ble_on_notification(
                                    cmd.connection_id,
                                    sub_id,
                                    reply[..res.reply_len].to_vec(),
                                ));
                            }
                            if matches!(res.event, DirectReceiveEvent::RefreshRequested { .. }) {
                                if let Ok(fin) = guard.complete_refresh(true, &mut reply) {
                                    assert!(ble_on_notification(
                                        cmd.connection_id,
                                        sub_id,
                                        reply[..fin.reply_len].to_vec(),
                                    ));
                                }
                            }
                        }
                    }
                    assert!(ble_on_write_complete(
                        cmd.connection_id,
                        cmd.write_token,
                        None
                    ));
                }
                _ => {}
            });
        });

        (active_conn, active_sub)
    }

    #[test]
    fn bridged_ble_session_replays_od31_fixture_notify_before_write_and_reconnect() {
        let _hub_guard = TEST_HUB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        futures::executor::block_on(async {
            let (active_conn, active_sub) = install_sim_device_handler(9, 3, 0);

            let cancel = Arc::new(AtomicBool::new(false));
            let report = ble_run_upload_session(
                BleUploadSessionRequest {
                    channel_id: 0,
                    job_id: 1,
                    device_key: "sim-x4".to_owned(),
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
                    auto_contrast: false,
                    algorithm: "ordered".to_owned(),
                    refresh_mode: "full".to_owned(),
                },
                Arc::clone(&cancel),
            )
            .await
            .unwrap();

            assert!(report.simulated);
            assert_eq!(report.outcome, "completed", "ble error={:?}", report.error);
            assert!(report.config_read_ok);
            assert_eq!(report.panel_width, 9);
            assert_eq!(report.panel_height, 3);
            assert!(report.writes > 0);

            // Stale callbacks from old connection/subscription must be rejected cleanly.
            let old_conn = *active_conn.lock().unwrap();
            let old_sub = *active_sub.lock().unwrap();
            assert!(!ble_on_notification(old_conn, old_sub, vec![0x00, 0x01]));
            assert!(!ble_on_write_complete(old_conn, 999, None));

            // Back-to-back second session on the same device_key must not wedge.
            let report2 = ble_run_upload_session(
                BleUploadSessionRequest {
                    channel_id: 0,
                    job_id: 2,
                    device_key: "sim-x4".to_owned(),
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
                    auto_contrast: false,
                    algorithm: "ordered".to_owned(),
                    refresh_mode: "full".to_owned(),
                },
                Arc::clone(&cancel),
            )
            .await
            .unwrap();
            assert_eq!(
                report2.outcome, "completed",
                "second session error={:?}",
                report2.error
            );
        });
    }

    #[test]
    fn concurrent_session_rejected_and_guard_releases_on_drop() {
        let _hub_guard = TEST_HUB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let emitted_clone = Arc::clone(&emitted);
        set_test_command_handler(move |cmd| {
            emitted_clone.lock().unwrap().push(cmd);
        });

        let active = Arc::new(Mutex::new(Some(777u64)));
        let sid = begin_ble_session(0, 98, "drop-test-x4", None).unwrap();
        {
            let mut hub = bridge_hub().lock().unwrap();
            hub.connections.insert(
                777,
                ActiveConnection {
                    session_id: sid,
                    channel_id: 0,
                    device_id: DeviceId(1),
                    route_id: RouteId(1),
                    device_key: "drop-test-x4".to_owned(),
                    handle: ConnectionHandle(777),
                    generation: ConnectionGeneration(1),
                    subscription_id: 1,
                    session: None,
                    pending_writes: HashMap::new(),
                },
            );
        }

        {
            let _guard = BleSessionGuard::new(sid, Arc::clone(&active));
            // While drop-test-x4 is active, a second concurrent session to the same device must be rejected.
            let dup = futures::executor::block_on(ble_run_upload_session(
                BleUploadSessionRequest {
                    channel_id: 0,
                    job_id: 99,
                    device_key: "drop-test-x4".to_owned(),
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
                    auto_contrast: false,
                    algorithm: "ordered".to_owned(),
                    refresh_mode: "full".to_owned(),
                },
                Arc::new(AtomicBool::new(false)),
            ));
            assert_eq!(
                dup.unwrap_err(),
                "BLE session already in progress for drop-test-x4"
            );
            // Guard dropped without disarm_disconnect() -> must clear active_devices and emit disconnect.
        }
        let hub = bridge_hub().lock().unwrap();
        assert!(!hub.active_devices.contains_key("drop-test-x4"));
        assert!(!hub.sessions.contains_key(&sid));
        assert!(!hub.connections.contains_key(&777));
        drop(hub);
        let cmds = emitted.lock().unwrap();
        assert!(cmds
            .iter()
            .any(|c| c.kind == "disconnect" && c.connection_id == 777));
    }

    #[test]
    fn ble_probe_tag_caches_panel_and_upload_emits_probing_metadata() {
        let _hub_guard = TEST_HUB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        futures::executor::block_on(async {
            let progress_events = Arc::new(Mutex::new(Vec::<BleProgressEvent>::new()));
            {
                let mut hub = bridge_hub().lock().unwrap();
                hub.known_panels.remove("probe-x4");
                hub.known_palettes.remove(&("probe-x4".to_owned(), 0, None));
                let pe = Arc::clone(&progress_events);
                hub.progress_sinks.insert(
                    0,
                    Box::new(move |ev| {
                        pe.lock().unwrap().push(ev);
                    }),
                );
            }
            let _ = install_sim_device_handler(9, 3, 0);

            let cancel = Arc::new(AtomicBool::new(false));
            let probed = ble_probe_tag(0, 10, "probe-x4".to_owned(), Arc::clone(&cancel))
                .await
                .unwrap();
            assert_eq!(probed.device_key, "probe-x4");
            assert!(probed.config_read_ok);
            assert_eq!(probed.panel_width, 9);
            assert_eq!(probed.panel_height, 3);
            assert_eq!(probed.color_scheme_wire, 0);
            {
                let hub = bridge_hub().lock().unwrap();
                assert_eq!(
                    hub.known_panels.get("probe-x4").copied(),
                    Some((9, 3, ColorScheme::Mono1Bpp))
                );
            }

            let report = ble_run_upload_session(
                BleUploadSessionRequest {
                    channel_id: 0,
                    job_id: 11,
                    device_key: "probe-x4".to_owned(),
                    simulated: true,
                    fixture_name: Some("mono_odd".to_owned()),
                    width: 0,
                    height: 0,
                    color_scheme_wire: 0xFF,
                    drive_mode: None,
                    rgba: Vec::new(),
                    encoded_image: Vec::new(),
                    rotation_deg: 0,
                    fit_mode: "cover".to_owned(),
                    contrast: 1.0,
                    auto_contrast: false,
                    algorithm: "ordered".to_owned(),
                    refresh_mode: "full".to_owned(),
                },
                Arc::clone(&cancel),
            )
            .await
            .unwrap();
            assert_eq!(report.outcome, "completed");

            let events = progress_events.lock().unwrap();
            assert!(events.iter().any(|ev| {
                ev.job_id == 11
                    && ev.stage == "probing"
                    && ev.panel_width == 9
                    && ev.panel_height == 3
                    && ev.color_scheme_wire == 0
            }));
        });
    }

    #[test]
    fn remap_gray4_pixels_matches_target_code_map() {
        let mut pixels = [0u8, 1, 2, 3];
        remap_gray4_pixels(&mut pixels, [3, 2, 1, 0]);
        // GRAY4_DEFAULT_CODE_MAP = [3, 1, 2, 0] -> applying it to remapped pixels
        // must produce [3, 2, 1, 0].
        const DEFAULT_MAP: [u8; 4] = [3, 1, 2, 0];
        let wire_codes: Vec<u8> = pixels
            .iter()
            .map(|&p| DEFAULT_MAP[usize::from(p)])
            .collect();
        assert_eq!(wire_codes, vec![3, 2, 1, 0]);
    }

    #[test]
    fn ble_probe_and_upload_advertise_and_select_drive_modes() {
        let _hub_guard = TEST_HUB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        futures::executor::block_on(async {
            let active_sub = Arc::new(Mutex::new(0u64));
            let sub_clone = Arc::clone(&active_sub);
            let sent_drive_mode = Arc::new(Mutex::new(None::<u8>));
            let sent_drive_mode_clone = Arc::clone(&sent_drive_mode);

            set_test_command_handler(move |cmd| {
                let sub_ref = Arc::clone(&sub_clone);
                let sent_mode_ref = Arc::clone(&sent_drive_mode_clone);
                std::thread::spawn(move || match cmd.kind.as_str() {
                    "connect" => {
                        assert!(ble_on_connected(cmd.connection_id));
                    }
                    "disconnect" => {}
                    "discover_and_subscribe" => {
                        *sub_ref.lock().unwrap() = cmd.subscription_id;
                        assert!(ble_on_gatt_ready(
                            cmd.connection_id,
                            cmd.subscription_id,
                            true,
                            true,
                            true,
                            Some(247),
                            None,
                            None,
                        )
                        .is_ok());
                    }
                    "write" => {
                        let sub_id = *sub_ref.lock().unwrap();
                        let op = cmd.data.get(1).copied().map(u32::from).unwrap_or(0);
                        if op == wire::CMD_READ_IDENT {
                            assert!(ble_on_notification(
                                cmd.connection_id,
                                sub_id,
                                vec![
                                    wire::RESP_ACK as u8,
                                    wire::CMD_READ_IDENT as u8,
                                    0,
                                    0,
                                    0,
                                    0,
                                    0,
                                    0
                                ],
                            ));
                            assert!(ble_on_write_complete(
                                cmd.connection_id,
                                cmd.write_token,
                                None
                            ));
                            return;
                        }
                        if op == wire::CMD_CONFIG_READ {
                            let mut disp = od_proto::generated::tlv_schema::DisplayConfig::zeroed();
                            disp.set_pixel_width(8);
                            disp.set_pixel_height(4);
                            disp.set_color_scheme(0);
                            disp.set_transmission_modes(0);

                            let mut mode0 = [0u8; 37];
                            mode0[1] = 0;
                            mode0[2..6].copy_from_slice(b"full");
                            mode0[14] = 0;
                            mode0[15] = 1;

                            let mut mode3 = [0u8; 37];
                            mode3[1] = 3;
                            mode3[2..7].copy_from_slice(b"gray4");
                            mode3[14] = 5;
                            mode3[15] = 1;

                            let mut mode9 = [0u8; 37];
                            mode9[1] = 9;
                            mode9[2..10].copy_from_slice(b"colour24");
                            mode9[14] = 4;
                            mode9[15] = 3;

                            let mut body = vec![0u8, 0u8, 1u8, 0u8, 0x20u8];
                            body.extend_from_slice(disp.as_bytes());
                            body.extend_from_slice(&[1u8, 0xaeu8, 37, 0]);
                            body.extend_from_slice(&mode0);
                            body.extend_from_slice(&[2u8, 0xaeu8, 37, 0]);
                            body.extend_from_slice(&mode3);
                            body.extend_from_slice(&[3u8, 0xaeu8, 37, 0]);
                            body.extend_from_slice(&mode9);

                            let total_len = (body.len() + 2) as u16;
                            body[0..2].copy_from_slice(&total_len.to_le_bytes());
                            let crc = od_proto::config::config_crc(&body).unwrap();
                            body.extend_from_slice(&crc.to_le_bytes());
                            let env =
                                od_proto::config::FlexEnvelope::parse_validated(&body).unwrap();
                            let _ =
                                od_proto::drive_modes::derive_primary_display_capabilities(&env)
                                    .unwrap();
                            let first_cap = od_proto::config_read::FIRST_DATA_LEN;
                            let first_len = body.len().min(first_cap);
                            let mut cfg0 =
                                vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0];
                            cfg0.extend_from_slice(&total_len.to_le_bytes());
                            cfg0.extend_from_slice(&body[..first_len]);
                            assert!(ble_on_notification(cmd.connection_id, sub_id, cfg0));
                            if first_len < body.len() {
                                let mut cfg1 =
                                    vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8, 1, 0];
                                cfg1.extend_from_slice(&body[first_len..]);
                                assert!(ble_on_notification(cmd.connection_id, sub_id, cfg1));
                            }
                            assert!(ble_on_write_complete(
                                cmd.connection_id,
                                cmd.write_token,
                                None
                            ));
                            return;
                        }
                        if op == wire::CMD_DRIVE_WRITE_START {
                            *sent_mode_ref.lock().unwrap() = cmd.data.get(2).copied();
                            assert!(ble_on_notification(
                                cmd.connection_id,
                                sub_id,
                                vec![
                                    wire::RESP_ACK as u8,
                                    wire::RESP_DRIVE_WRITE_START as u8,
                                    3,
                                    1,
                                    22
                                ],
                            ));
                            assert!(ble_on_write_complete(
                                cmd.connection_id,
                                cmd.write_token,
                                None
                            ));
                            return;
                        }
                        if op == wire::CMD_DIRECT_WRITE_DATA {
                            assert!(ble_on_notification(
                                cmd.connection_id,
                                sub_id,
                                vec![wire::RESP_ACK as u8, wire::RESP_DIRECT_WRITE_DATA_ACK as u8],
                            ));
                            assert!(ble_on_write_complete(
                                cmd.connection_id,
                                cmd.write_token,
                                None
                            ));
                            return;
                        }
                        if op == wire::CMD_DIRECT_WRITE_END {
                            assert!(ble_on_notification(
                                cmd.connection_id,
                                sub_id,
                                vec![wire::RESP_ACK as u8, wire::RESP_DIRECT_WRITE_END_ACK as u8],
                            ));
                            assert!(ble_on_notification(
                                cmd.connection_id,
                                sub_id,
                                vec![
                                    wire::RESP_ACK as u8,
                                    wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                                ],
                            ));
                            assert!(ble_on_write_complete(
                                cmd.connection_id,
                                cmd.write_token,
                                None
                            ));
                            return;
                        }
                        assert!(ble_on_write_complete(
                            cmd.connection_id,
                            cmd.write_token,
                            None
                        ));
                    }
                    _ => {}
                });
            });

            let cancel = Arc::new(AtomicBool::new(false));
            let probed = ble_probe_tag(0, 20, "mode-x4".to_owned(), Arc::clone(&cancel))
                .await
                .unwrap();
            assert!(probed.config_read_ok, "probed={probed:?}");
            assert_eq!(probed.drive_modes.len(), 3, "probed={probed:?}");
            assert_eq!(probed.drive_modes[0].name, "full");
            assert!(probed.drive_modes[0].supported);
            assert_eq!(probed.drive_modes[1].mode_index, 3);
            assert_eq!(probed.drive_modes[1].name, "gray4");
            assert_eq!(probed.drive_modes[1].color_scheme_wire, 5);
            assert!(probed.drive_modes[1].supported);
            assert_eq!(probed.drive_modes[2].mode_index, 9);
            assert!(!probed.drive_modes[2].supported);
            assert_eq!(
                ble_get_cached_tag_config("mode-x4".to_owned()).as_ref(),
                Some(&probed)
            );

            // Upload using explicit drive_mode=3 (Gray4).
            let report = ble_run_upload_session(
                BleUploadSessionRequest {
                    channel_id: 0,
                    job_id: 21,
                    device_key: "mode-x4".to_owned(),
                    simulated: true,
                    fixture_name: None,
                    width: 8,
                    height: 4,
                    color_scheme_wire: 0xFF,
                    drive_mode: Some(3),
                    rgba: Vec::new(),
                    encoded_image: Vec::new(),
                    rotation_deg: 0,
                    fit_mode: "cover".to_owned(),
                    contrast: 1.0,
                    auto_contrast: false,
                    algorithm: "ordered".to_owned(),
                    refresh_mode: "full".to_owned(),
                },
                Arc::clone(&cancel),
            )
            .await
            .unwrap();
            assert_eq!(report.outcome, "completed", "err={:?}", report.error);
            assert_eq!(report.color_scheme_wire, 5);
            assert_eq!(*sent_drive_mode.lock().unwrap(), Some(3));

            // Multi-pass drive_mode=9 must be rejected cleanly.
            let err = ble_run_upload_session(
                BleUploadSessionRequest {
                    channel_id: 0,
                    job_id: 22,
                    device_key: "mode-x4".to_owned(),
                    simulated: true,
                    fixture_name: None,
                    width: 8,
                    height: 4,
                    color_scheme_wire: 0xFF,
                    drive_mode: Some(9),
                    rgba: Vec::new(),
                    encoded_image: Vec::new(),
                    rotation_deg: 0,
                    fit_mode: "cover".to_owned(),
                    contrast: 1.0,
                    auto_contrast: false,
                    algorithm: "ordered".to_owned(),
                    refresh_mode: "full".to_owned(),
                },
                Arc::clone(&cancel),
            )
            .await
            .unwrap_err();
            assert!(err.contains("multi-pass"));
        });
    }

    #[test]
    fn ble_drive_mode_pipelined_refusal_falls_back_to_direct() {
        let _hub_guard = TEST_HUB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        futures::executor::block_on(async {
            let active_sub = Arc::new(Mutex::new(0u64));
            let sub_clone = Arc::clone(&active_sub);
            let saw_pipelined_refusal = Arc::new(Mutex::new(false));
            let saw_direct_fallback = Arc::new(Mutex::new(false));
            let saw_direct_uncompressed_size = Arc::new(Mutex::new(0u32));
            let saw_direct_payload_bytes = Arc::new(Mutex::new(0usize));
            let refusal_ref = Arc::clone(&saw_pipelined_refusal);
            let direct_ref = Arc::clone(&saw_direct_fallback);
            let size_ref = Arc::clone(&saw_direct_uncompressed_size);
            let payload_ref = Arc::clone(&saw_direct_payload_bytes);

            set_test_command_handler(move |cmd| {
                let sub_ref = Arc::clone(&sub_clone);
                let refusal_ref = Arc::clone(&refusal_ref);
                let direct_ref = Arc::clone(&direct_ref);
                let size_ref = Arc::clone(&size_ref);
                let payload_ref = Arc::clone(&payload_ref);
                std::thread::spawn(move || match cmd.kind.as_str() {
                    "connect" => {
                        assert!(ble_on_connected(cmd.connection_id));
                    }
                    "disconnect" => {}
                    "discover_and_subscribe" => {
                        *sub_ref.lock().unwrap() = cmd.subscription_id;
                        assert!(ble_on_gatt_ready(
                            cmd.connection_id,
                            cmd.subscription_id,
                            true,
                            true,
                            true,
                            Some(247),
                            None,
                            None,
                        )
                        .is_ok());
                    }
                    "write" => {
                        let sub_id = *sub_ref.lock().unwrap();
                        let op = cmd.data.get(1).copied().map(u32::from).unwrap_or(0);
                        if op == wire::CMD_READ_IDENT {
                            assert!(ble_on_notification(
                                cmd.connection_id,
                                sub_id,
                                vec![
                                    wire::RESP_ACK as u8,
                                    wire::CMD_READ_IDENT as u8,
                                    0,
                                    0,
                                    0,
                                    0,
                                    0,
                                    0,
                                ],
                            ));
                            assert!(ble_on_write_complete(
                                cmd.connection_id,
                                cmd.write_token,
                                None
                            ));
                            return;
                        }
                        if op == wire::CMD_CONFIG_READ {
                            let mut disp = od_proto::generated::tlv_schema::DisplayConfig::zeroed();
                            disp.set_pixel_width(8);
                            disp.set_pixel_height(4);
                            disp.set_color_scheme(0);
                            disp.set_transmission_modes(
                                wire::OD_TRANSMISSION_MODE_PIPE_WRITE as u8,
                            );

                            let mut mode3 = [0u8; 37];
                            mode3[1] = 3;
                            mode3[2..7].copy_from_slice(b"gray4");
                            mode3[14] = 5;
                            mode3[15] = 1;

                            let mut body = vec![0u8, 0u8, 1u8, 0u8, 0x20u8];
                            body.extend_from_slice(disp.as_bytes());
                            body.extend_from_slice(&[1u8, 0xaeu8, 37, 0]);
                            body.extend_from_slice(&mode3);
                            let total_len = (body.len() + 2) as u16;
                            body[0..2].copy_from_slice(&total_len.to_le_bytes());
                            let crc = od_proto::config::config_crc(&body).unwrap();
                            body.extend_from_slice(&crc.to_le_bytes());
                            let mut cfg =
                                vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0];
                            cfg.extend_from_slice(&total_len.to_le_bytes());
                            cfg.extend_from_slice(&body);
                            assert!(ble_on_notification(cmd.connection_id, sub_id, cfg));
                            assert!(ble_on_write_complete(
                                cmd.connection_id,
                                cmd.write_token,
                                None
                            ));
                            return;
                        }
                        if op == wire::CMD_DRIVE_WRITE_START {
                            let flags = cmd.data.get(4).copied().unwrap_or(0);
                            if (flags & (wire::DRIVE_WRITE_FLAG_PIPELINED as u8)) != 0 {
                                *refusal_ref.lock().unwrap() = true;
                                assert!(ble_on_notification(
                                    cmd.connection_id,
                                    sub_id,
                                    vec![
                                        wire::RESP_NACK as u8,
                                        wire::RESP_DRIVE_WRITE_START as u8,
                                        wire::OD_ERR_DRIVE_UNSUPPORTED as u8,
                                        3,
                                    ],
                                ));
                            } else {
                                *direct_ref.lock().unwrap() = true;
                                if (flags & (wire::DRIVE_WRITE_FLAG_COMPRESSED as u8)) != 0 {
                                    if cmd.data.len() >= 11 {
                                        *size_ref.lock().unwrap() = u32::from_le_bytes([
                                            cmd.data[7],
                                            cmd.data[8],
                                            cmd.data[9],
                                            cmd.data[10],
                                        ]);
                                        *payload_ref.lock().unwrap() += cmd.data.len() - 11;
                                    }
                                } else if cmd.data.len() > 7 {
                                    *payload_ref.lock().unwrap() += cmd.data.len() - 7;
                                }
                                assert!(ble_on_notification(
                                    cmd.connection_id,
                                    sub_id,
                                    vec![
                                        wire::RESP_ACK as u8,
                                        wire::RESP_DRIVE_WRITE_START as u8,
                                        3,
                                        1,
                                        22,
                                    ],
                                ));
                            }
                            assert!(ble_on_write_complete(
                                cmd.connection_id,
                                cmd.write_token,
                                None
                            ));
                            return;
                        }
                        if op == wire::CMD_DIRECT_WRITE_DATA {
                            *payload_ref.lock().unwrap() += cmd.data.len().saturating_sub(2);
                            assert!(ble_on_notification(
                                cmd.connection_id,
                                sub_id,
                                vec![wire::RESP_ACK as u8, wire::RESP_DIRECT_WRITE_DATA_ACK as u8],
                            ));
                            assert!(ble_on_write_complete(
                                cmd.connection_id,
                                cmd.write_token,
                                None
                            ));
                            return;
                        }
                        if op == wire::CMD_DIRECT_WRITE_END {
                            assert!(ble_on_notification(
                                cmd.connection_id,
                                sub_id,
                                vec![wire::RESP_ACK as u8, wire::RESP_DIRECT_WRITE_END_ACK as u8],
                            ));
                            assert!(ble_on_notification(
                                cmd.connection_id,
                                sub_id,
                                vec![
                                    wire::RESP_ACK as u8,
                                    wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                                ],
                            ));
                            assert!(ble_on_write_complete(
                                cmd.connection_id,
                                cmd.write_token,
                                None
                            ));
                            return;
                        }
                        assert!(ble_on_write_complete(
                            cmd.connection_id,
                            cmd.write_token,
                            None
                        ));
                    }
                    _ => {}
                });
            });

            let cancel = Arc::new(AtomicBool::new(false));
            let report = ble_run_upload_session(
                BleUploadSessionRequest {
                    channel_id: 0,
                    job_id: 23,
                    device_key: "stock-75".to_owned(),
                    simulated: true,
                    fixture_name: None,
                    width: 8,
                    height: 4,
                    color_scheme_wire: 0xFF,
                    drive_mode: Some(3),
                    rgba: Vec::new(),
                    encoded_image: Vec::new(),
                    rotation_deg: 0,
                    fit_mode: "cover".to_owned(),
                    contrast: 1.0,
                    auto_contrast: false,
                    algorithm: "ordered".to_owned(),
                    refresh_mode: "full".to_owned(),
                },
                cancel,
            )
            .await
            .unwrap();
            assert_eq!(report.outcome, "completed", "err={:?}", report.error);
            assert_eq!(report.color_scheme_wire, 5);
            assert!(*saw_pipelined_refusal.lock().unwrap());
            assert!(*saw_direct_fallback.lock().unwrap());
            assert_eq!(*saw_direct_payload_bytes.lock().unwrap(), 8);
        });
    }

    #[test]
    fn concurrent_distinct_devices_upload_in_parallel_on_separate_channels() {
        let _hub_guard = TEST_HUB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let ch_a = ble_allocate_channel_id();
        let ch_b = ble_allocate_channel_id();
        assert_ne!(ch_a, ch_b);

        let _ = install_sim_device_handler_for(ch_a, 9, 3, 0);
        let _ = install_sim_device_handler_for(ch_b, 9, 3, 0);

        let make_req = |channel_id: u64, job_id: u64, key: &str| BleUploadSessionRequest {
            channel_id,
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
            auto_contrast: false,
            algorithm: "ordered".to_owned(),
            refresh_mode: "full".to_owned(),
        };

        let t_a = std::thread::spawn(move || {
            futures::executor::block_on(ble_run_upload_session(
                make_req(ch_a, 501, "concurrent-tag-a"),
                Arc::new(AtomicBool::new(false)),
            ))
        });
        let t_b = std::thread::spawn(move || {
            futures::executor::block_on(ble_run_upload_session(
                make_req(ch_b, 502, "concurrent-tag-b"),
                Arc::new(AtomicBool::new(false)),
            ))
        });

        let rep_a = t_a.join().unwrap().unwrap();
        let rep_b = t_b.join().unwrap().unwrap();
        assert_eq!(rep_a.outcome, "completed", "err={:?}", rep_a.error);
        assert_eq!(rep_b.outcome, "completed", "err={:?}", rep_b.error);
        assert_eq!(rep_a.device_key, "concurrent-tag-a");
        assert_eq!(rep_b.device_key, "concurrent-tag-b");

        ble_close_channel(ch_a);
        ble_close_channel(ch_b);
    }
}
