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

use od_host::auth::VaultAuthTransport;
use od_host::ble::contract::{
    discover_opendisplay_characteristic, BleAdapterSession, BleAdvertisementInput,
    BleCharacteristicCandidate, BleCharacteristicProps, BleConnectionId, BleDeviceKey,
    BleGattDiscoveryResult, BleManufacturerPayload, BleMtuLimits, BleScanTracker, BleSessionEvent,
    BleWriteMode, BleWriteToken, ScanGeneration, OPENDISPLAY_CHAR_UUID_16,
    OPENDISPLAY_SERVICE_UUID_16,
};
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::MemoryStorage;
use od_host::coordinator::types::{
    CalibrationSummary, CallerId, CallerPermissions, ConnectionGeneration, ConnectionHandle,
    CoordinatorConfig, CoordinatorEffect, CoordinatorEvent, DeviceId, FailureReason, JobSpec,
    RouteCapabilities, RouteKind, RouteSelection, TerminalOutcome, TimeoutPhase, WriteId,
};
use od_host::coordinator::Coordinator;
use od_host::report::{opcode_label, CommandTimingEvent, TransportMetrics};
use od_host::scripted::load_named_fixture;
use od_host::update::{
    AsyncClock, AsyncTransport, Diff, Display, IndexedFrame, UpdateError, UpdateKind, UpdateOptions,
};
use od_imaging::ColorScheme;
use od_photo::{CalibrationEntry, DisplayPalette};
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
pub struct DiscoveredDisplay {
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
    pub tag: Option<DiscoveredDisplay>,
}

/// Single source of truth for Rust coordinator and Dart GATT timeout budgets.
///
/// Compile-time assertions guarantee every platform GATT call times out strictly
/// before the enclosing Rust coordinator timer fires, preventing hung Android
/// GATT callbacks from trapping `_cmdQueue` or racing coordinator timeouts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TransportTimeoutBudget {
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

pub const BLE_TIMEOUT_BUDGET: TransportTimeoutBudget = TransportTimeoutBudget {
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

impl TransportTimeoutBudget {
    pub fn coordinator_config(self) -> CoordinatorConfig {
        CoordinatorConfig {
            connect_timeout_ms: self.connect_timeout_ms,
            refresh_timeout_ms: self.refresh_timeout_ms,
            upload_inactivity_timeout_ms: self.upload_inactivity_timeout_ms,
            ..CoordinatorConfig::default()
        }
    }
}

pub fn ble_timeout_budget() -> TransportTimeoutBudget {
    BLE_TIMEOUT_BUDGET
}

/// Outbound GATT write command emitted by a single [`BleLinkHandle`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleTxCommand {
    pub write_token: u64,
    pub with_response: bool,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct BleUploadSessionRequest {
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
    pub exposure: f32,
    pub saturation: f32,
    pub tone_map_knee: f32,
    pub auto_contrast: bool,
    pub gamma: Option<f64>,
    pub shadow_boost: Option<f64>,
    pub highlight_compress: Option<f64>,
    pub vibrance: Option<f64>,
    pub sharpen: Option<f64>,
    pub matte_px: Option<u16>,
    pub algorithm: String,
    pub refresh_mode: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransferSessionReport {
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
pub struct DisplayDriveMode {
    pub mode_index: u8,
    pub name: String,
    pub color_scheme_wire: u8,
    pub passes: u8,
    pub supported: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbedDisplayConfig {
    pub device_key: String,
    pub config_read_ok: bool,
    pub panel_width: u16,
    pub panel_height: u16,
    pub color_scheme_wire: u8,
    pub has_calibration: bool,
    pub drive_modes: Vec<DisplayDriveMode>,
    pub friendly_name: Option<String>,
    pub model_name: Option<String>,
    pub manufacturer_name: Option<String>,
    pub device_location: Option<String>,
    pub active_width_mm: u16,
    pub active_height_mm: u16,
    pub screen_diagonal_tenths_inch: u16,
    pub display_count: u8,
    pub capacity_estimator_wire: Option<u8>,
    pub power_mode_wire: Option<u8>,
}

use crate::progress::{upload_progress_phase, UPLOAD_PROGRESS_END};

#[derive(Clone, Debug, PartialEq)]
pub struct TransferProgressEvent {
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

pub fn ble_list_discovered_tags() -> Vec<DiscoveredDisplay> {
    let reg = scan_registry().lock().unwrap_or_else(|e| e.into_inner());
    reg.tracker
        .devices()
        .map(|d| DiscoveredDisplay {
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
            let discovered = reg
                .tracker
                .devices()
                .find(|d| d.device_key.0 == input.device_key);
            if let Some(d) = discovered {
                if let Some(msd) = d.msd {
                    if matches!(
                        msd.format,
                        od_proto::identity::MsdFormat::V1 { flags, .. } if flags.reboot_flag()
                    ) {
                        let target = crate::cache::PhysicalTargetId::canonicalize(
                            &crate::cache::RouteAlias::new(&input.device_key),
                        );
                        device_cache()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .invalidate_for_reboot(&target);
                    }
                }
            }
            let tag = discovered.map(|d| DiscoveredDisplay {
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

pub(crate) use crate::cache::{
    device_cache, discard_prepared_upload_frame, init_tag_cache_from_store_path,
};

/// Pre-dithers an upload frame *before* opening a BLE connection whenever the
/// tag's [`DeviceSnapshot`] is already cached (`OD-154` / `OD-170`).
/// Returns `Ok(true)` if a frame was prepared and published for `req.job_id`,
/// or `Ok(false)` on cache miss or stale config revision.
pub fn ble_prepare_upload_frame(req: BleUploadSessionRequest) -> Result<bool, String> {
    crate::prepare::pre_prepare_upload_frame(crate::prepare::UploadPreparationInput {
        job_id: req.job_id,
        route_alias: crate::cache::RouteAlias::new(req.device_key),
        width_hint: req.width,
        height_hint: req.height,
        color_scheme_wire: req.color_scheme_wire,
        drive_mode: req.drive_mode,
        source: crate::prepare::UploadImageSource::from_parts(
            req.fixture_name,
            req.rgba,
            req.encoded_image,
        ),
        settings: crate::prepare::UploadImageSettings {
            rotation_deg: req.rotation_deg,
            fit_mode: req.fit_mode,
            contrast: req.contrast,
            exposure: req.exposure,
            saturation: req.saturation,
            tone_map_knee: req.tone_map_knee,
            auto_contrast: req.auto_contrast,
            gamma: req.gamma,
            shadow_boost: req.shadow_boost,
            highlight_compress: req.highlight_compress,
            vibrance: req.vibrance,
            sharpen: req.sharpen,
            matte_px: req.matte_px,
            algorithm: req.algorithm,
            refresh_mode: req.refresh_mode,
        },
    })
}

pub use crate::lease::{
    ble_allocate_owner_id, transport_active_lease_count, transport_is_target_leased,
    transport_mark_lease_retiring, transport_release_target_lease, transport_retire_owner_leases,
    transport_try_acquire_target_lease, TargetLeaseGrant,
};

/// Acquires a process-wide per-device exclusive BLE lease for `device_key`
/// bound to `(owner_id, job_id)`. Delegates to the unified target lease registry.
pub fn ble_try_acquire_device_lease(device_key: String, owner_id: u64, job_id: u64) -> bool {
    transport_try_acquire_target_lease(device_key, owner_id, job_id, job_id, "ble".to_owned())
        .acquired
}

/// Releases the per-device BLE lease iff currently held by `(owner_id, job_id)`.
pub fn ble_release_device_lease(device_key: String, owner_id: u64, job_id: u64) -> bool {
    crate::lease::release_by_owner_job(&device_key, owner_id, job_id)
}

/// Releases all per-device leases held by `owner_id` and cancels their active jobs.
pub fn ble_release_owner_leases(owner_id: u64) -> u32 {
    transport_retire_owner_leases(owner_id)
}

/// Android JNI entrypoint invoked by `TransportOwnerNativeBridge` when a headless
/// or Activity Flutter engine is torn down before Dart cleanup can complete (`OD-149`).
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_opendisplay_opendisplay_1studio_TransportOwnerNativeBridge_nativeRetireOwnerLeases(
    _env: *mut core::ffi::c_void,
    _class: *mut core::ffi::c_void,
    owner_id: i64,
) -> i32 {
    if owner_id <= 0 {
        return 0;
    }
    let retired = transport_retire_owner_leases(owner_id as u64);
    i32::try_from(retired).unwrap_or(i32::MAX)
}

type TxSinkFn = Arc<dyn Fn(BleTxCommand) + Send + Sync>;
type ProgressSinkFn = Arc<dyn Fn(TransferProgressEvent) + Send + Sync>;

struct BleLinkInner {
    device_key: String,
    disc: BleGattDiscoveryResult,
    limits: BleMtuLimits,
    physically_disconnected: bool,
    session: Option<BleAdapterSession>,
    device_id: DeviceId,
    handle: ConnectionHandle,
    generation: ConnectionGeneration,
    session_epoch: u64,
    next_link_write_token: u64,
    pending_writes: HashMap<u64, (u64, BleWriteToken, WriteId)>,
    events: VecDeque<CoordinatorEvent>,
    waker: Option<Waker>,
    tx_sink: Option<TxSinkFn>,
    progress_sink: Option<ProgressSinkFn>,
    job_id: u64,
    expected_total_bytes: u64,
    last_sent_bytes: u64,
    last_acked_bytes: u64,
    last_progress_emit_ms: u64,
    last_progress_fraction: f64,
    active_panel_width: u16,
    active_panel_height: u16,
    active_color_scheme_wire: u8,
    actually_compressed: bool,
    metrics: TransportMetrics,
    start_instant: Instant,
}

impl BleLinkInner {
    fn elapsed_us(&self) -> u64 {
        u64::try_from(self.start_instant.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    fn reset_wire_payload_for_start(&mut self) {
        self.last_sent_bytes = 0;
        self.last_acked_bytes = 0;
    }

    fn push_event(&mut self, ev: CoordinatorEvent) {
        self.events.push_back(ev);
        if let Some(w) = self.waker.take() {
            w.wake();
        }
    }

    fn emit_progress(
        &mut self,
        stage: &str,
        fraction: f64,
        bytes_sent: u64,
        bytes_acked: u64,
        total_bytes: u64,
    ) {
        let elapsed_ms = self.elapsed_us() / 1_000;
        let clamped = fraction.clamp(0.0, 1.0);
        let clamped_sent = if total_bytes > 0 {
            bytes_sent.min(total_bytes)
        } else {
            bytes_sent
        };
        let clamped_acked = bytes_acked.min(clamped_sent);
        self.last_progress_emit_ms = elapsed_ms;
        self.last_progress_fraction = clamped;
        if let Some(sink) = &self.progress_sink {
            sink(TransferProgressEvent {
                job_id: self.job_id,
                stage: stage.to_owned(),
                fraction: clamped,
                bytes_sent: clamped_sent,
                bytes_acked: clamped_acked,
                total_bytes,
                writes: self.metrics.image_writes as u64,
                elapsed_ms,
                panel_width: self.active_panel_width,
                panel_height: self.active_panel_height,
                color_scheme_wire: self.active_color_scheme_wire,
            });
        }
    }

    fn emit_terminal_progress(&mut self, stage: &str, fallback_total: u64) {
        let total = if self.expected_total_bytes > 0 {
            self.expected_total_bytes
        } else {
            fallback_total
        };
        let (fraction, bytes_sent, bytes_acked) = if stage == "completed" {
            (1.0, total, total)
        } else {
            (
                self.last_progress_fraction.clamp(0.0, 1.0),
                self.last_sent_bytes.min(total),
                self.last_acked_bytes.min(total),
            )
        };
        self.emit_progress(stage, fraction, bytes_sent, bytes_acked, total);
    }

    fn dispatch_rx_frames(&mut self, frames: Vec<Vec<u8>>, elapsed_us: u64) {
        for frame in frames {
            let label = opcode_label("rx", &frame);
            if matches!(label, "DIRECT_END_ACK" | "PIPE_END_ACK") {
                self.metrics.end_ack_us = Some(elapsed_us);
                let total = if self.expected_total_bytes > 0 {
                    self.expected_total_bytes
                } else {
                    self.last_sent_bytes.max(self.metrics.encoded_bytes as u64)
                };
                self.last_sent_bytes = total;
                self.last_acked_bytes = total;
                self.emit_progress("refreshing", UPLOAD_PROGRESS_END, total, total, total);
            } else if label == "REFRESH_COMPLETE" {
                self.metrics.refresh_us = Some(elapsed_us);
            }
            self.metrics.record_command(CommandTimingEvent {
                offset_us: elapsed_us,
                dir: "rx",
                label,
                bytes: frame.len(),
            });
            let ev = CoordinatorEvent::Notification {
                device_id: self.device_id,
                handle: self.handle,
                generation: self.generation,
                frame,
            };
            self.push_event(ev);
        }
    }
}

/// Self-contained per-connection BLE session handle owned directly by Dart.
#[derive(Clone)]
pub struct BleLinkHandle {
    inner: Arc<Mutex<BleLinkInner>>,
}

impl BleLinkHandle {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        device_key: String,
        write: bool,
        write_without_response: bool,
        notify: bool,
        att_mtu: Option<u32>,
        max_write_override: Option<u32>,
        max_write_nr_override: Option<u32>,
    ) -> Result<Self, String> {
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
        let mut sess = BleAdapterSession::new(BleConnectionId(1), disc, limits, false, 4);
        sess.install_listener().map_err(|e| e.to_string())?;
        sess.finish_subscribe(Ok(())).map_err(|e| e.to_string())?;

        Ok(Self {
            inner: Arc::new(Mutex::new(BleLinkInner {
                device_key,
                disc,
                limits,
                physically_disconnected: false,
                session: Some(sess),
                device_id: DeviceId(0),
                handle: ConnectionHandle(1),
                generation: ConnectionGeneration(0),
                session_epoch: 1,
                next_link_write_token: 1,
                pending_writes: HashMap::new(),
                events: VecDeque::new(),
                waker: None,
                tx_sink: None,
                progress_sink: None,
                job_id: 0,
                expected_total_bytes: 0,
                last_sent_bytes: 0,
                last_acked_bytes: 0,
                last_progress_emit_ms: 0,
                last_progress_fraction: 0.0,
                active_panel_width: 0,
                active_panel_height: 0,
                active_color_scheme_wire: 0xFF,
                actually_compressed: false,
                metrics: TransportMetrics::default(),
                start_instant: Instant::now(),
            })),
        })
    }

    pub fn open_tx_stream(&self, sink: StreamSink<BleTxCommand>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.tx_sink = Some(Arc::new(move |cmd| {
            let _ = sink.add(cmd);
        }));
    }

    pub fn open_progress_stream(&self, sink: StreamSink<TransferProgressEvent>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.progress_sink = Some(Arc::new(move |ev| {
            let _ = sink.add(ev);
        }));
    }

    /// Associates this link with `(owner_id, job_id)` so forced engine retirement
    /// (`transport_retire_owner_leases`) can disconnect it even if the Dart isolate
    /// is destroyed before cleanup runs (`OD-149`).
    pub fn bind_owner_job(&self, owner_id: u64, job_id: u64) {
        let weak = Arc::downgrade(&self.inner);
        crate::lease::register_disconnect_hook(
            owner_id,
            job_id,
            Arc::new(move |reason| {
                if let Some(arc) = weak.upgrade() {
                    let handle = BleLinkHandle { inner: arc };
                    let _ = handle.on_disconnected(reason.to_owned());
                }
            }),
        );
    }

    #[cfg(test)]
    fn set_test_tx_handler(&self, handler: impl Fn(BleTxCommand) + Send + Sync + 'static) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.tx_sink = Some(Arc::new(handler));
    }

    #[cfg(test)]
    fn set_test_progress_handler(
        &self,
        handler: impl Fn(TransferProgressEvent) + Send + Sync + 'static,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.progress_sink = Some(Arc::new(handler));
    }

    pub fn on_write_complete(&self, write_token: u64, error: Option<String>) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed_us = inner.elapsed_us();
        let Some((write_epoch, session_token, coord_write_id)) =
            inner.pending_writes.remove(&write_token)
        else {
            return false;
        };
        if write_epoch != inner.session_epoch {
            return false;
        }
        let Some(sess) = inner.session.as_mut() else {
            return false;
        };
        let accepted = match &error {
            None => sess
                .on_write_completed(BleConnectionId(1), session_token)
                .unwrap_or(false),
            Some(_) => sess.on_write_failed(BleConnectionId(1), session_token),
        };
        if !accepted {
            return false;
        }
        let mut frames = Vec::new();
        if error.is_none() {
            while let Some(ev) = sess.pop_event() {
                if let BleSessionEvent::Notification { frame, .. } = ev {
                    frames.push(frame);
                }
            }
        }
        let device_id = inner.device_id;
        let handle = inner.handle;
        let generation = inner.generation;
        if let Some(err) = error {
            inner.push_event(CoordinatorEvent::WriteFailed {
                device_id,
                handle,
                generation,
                write_id: coord_write_id,
                reason: err,
            });
        } else {
            inner.dispatch_rx_frames(frames, elapsed_us);
            inner.metrics.last_local_complete_us = Some(elapsed_us);
            inner.push_event(CoordinatorEvent::WriteCompleted {
                device_id,
                handle,
                generation,
                write_id: coord_write_id,
            });
        }
        true
    }

    pub fn on_notification(&self, data: Vec<u8>) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let elapsed_us = inner.elapsed_us();
        let Some(sess) = inner.session.as_mut() else {
            return false;
        };
        let ok = sess
            .on_notification(BleConnectionId(1), data)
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
        inner.dispatch_rx_frames(frames, elapsed_us);
        true
    }

    pub fn on_disconnected(&self, reason: String) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.physically_disconnected = true;
        let Some(mut sess) = inner.session.take() else {
            return false;
        };
        let _ = sess.retire(&reason);
        let ev = CoordinatorEvent::Disconnected {
            device_id: inner.device_id,
            handle: inner.handle,
            generation: inner.generation,
        };
        inner.push_event(ev);
        true
    }

    fn limits_snapshot(&self) -> (Option<u32>, u32, u32) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = inner.session.as_ref() {
            let lim = sess.limits();
            return (
                lim.negotiated_att_mtu.map(|m| m as u32),
                lim.max_write_value as u32,
                lim.max_write_nr_value as u32,
            );
        }
        (None, 20, 20)
    }

    fn metrics_snapshot(&self) -> TransportMetrics {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .metrics
            .clone()
    }

    fn reset_attempt_metrics(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.metrics = TransportMetrics::default();
        inner.start_instant = Instant::now();
    }

    pub async fn probe(
        &self,
        job_id: u64,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<ProbedDisplayConfig, String> {
        let device_key = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.job_id = job_id;
            inner.start_instant = Instant::now();
            inner.device_key.clone()
        };
        let mut transport = BleLinkTransport { link: self.clone() };
        let ProbeOutput {
            snap,
            config_read_ok,
            ..
        } = match run_probe_phase(&device_key, None, &mut transport, &cancel_flag).await? {
            ProbeResult::Completed(out) => *out,
            ProbeResult::Cancelled => return Err("probe cancelled".to_owned()),
        };

        crate::prepare::assemble_and_cache_probe_result(
            &crate::cache::RouteAlias::new(&device_key),
            config_read_ok,
            &snap,
            true,
        )
    }

    /// Runs a live FW 3.0 SEC2 claim (`0x0054`/`0x0055`) over this connected BLE
    /// link and persists the device-committed 16-byte master key into the SQLite
    /// vault only after the device confirms commit (`tag_d`).
    #[allow(clippy::too_many_arguments)]
    pub async fn claim_sec2(
        &self,
        display_name: Option<String>,
        firmware_version: Option<String>,
        session_ttl_ms: Option<u64>,
        job_id: u64,
        now_ms: u64,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<crate::fleet::FleetClaimActionResult, String> {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (
                display_name,
                firmware_version,
                session_ttl_ms,
                job_id,
                now_ms,
                cancel_flag,
            );
            let device_key = self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .device_key
                .clone();
            return Ok(crate::fleet::FleetClaimActionResult {
                hardware_key: crate::cache::PhysicalTargetId::canonicalize(
                    &crate::cache::RouteAlias::new(&device_key),
                )
                .as_str()
                .to_owned(),
                outcome: "error".to_owned(),
                claim_state: "unclaimed".to_owned(),
                key_slot: None,
                key_generation: None,
                needs_reboot_after_write: false,
                message: "SQLite device vault is unavailable on wasm32".to_owned(),
                summary: None,
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (device_key, frag_max) = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.job_id = job_id;
                inner.start_instant = Instant::now();
                let frag = inner
                    .session
                    .as_ref()
                    .map(|s| s.limits().max_write_value)
                    .unwrap_or(inner.limits.max_write_value);
                (inner.device_key.clone(), frag)
            };

            let mut link = BleSec2FrameLink::new(self.clone(), cancel_flag);
            crate::fleet::claim_device_sec2_over_link(
                device_key,
                display_name,
                firmware_version,
                "ble".to_owned(),
                session_ttl_ms,
                Some(job_id),
                now_ms,
                frag_max,
                &mut link,
            )
            .await
        }
    }

    pub async fn run_upload(
        &self,
        req: BleUploadSessionRequest,
        cancel_flag: Arc<AtomicBool>,
    ) -> Result<TransferSessionReport, String> {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.job_id = req.job_id;
            inner.expected_total_bytes = 0;
            inner.reset_wire_payload_for_start();
            inner.last_progress_fraction = 0.0;
            inner.active_panel_width = 0;
            inner.active_panel_height = 0;
            inner.active_color_scheme_wire = 0xFF;
            inner.actually_compressed = false;
            inner.metrics = TransportMetrics::default();
            inner.start_instant = Instant::now();
            inner.emit_progress("probing", 0.15, 0, 0, 0);
        }

        let route_alias = crate::cache::RouteAlias::new(&req.device_key);
        let target_id = crate::cache::PhysicalTargetId::canonicalize(&route_alias);

        let spec_dither = if req.fixture_name.is_none() {
            let cache = device_cache().lock().unwrap_or_else(|e| e.into_inner());
            if cache.has_prepared_job(req.job_id) {
                None
            } else {
                let dims = if req.width > 0 && req.height > 0 {
                    let cached = cache.lookup_panel(&target_id);
                    let scheme = if req.color_scheme_wire == 0xFF {
                        cached.map(|c| c.2).unwrap_or(ColorScheme::Mono1Bpp)
                    } else {
                        ColorScheme::from_display_config(req.color_scheme_wire)
                            .unwrap_or(ColorScheme::Mono1Bpp)
                    };
                    Some((req.width, req.height, scheme))
                } else {
                    cache.lookup_panel(&target_id)
                };
                dims.and_then(|(w, h, scheme)| {
                    let pal = cache
                        .lookup_palette(&target_id, scheme, req.drive_mode)
                        .or_else(|| DisplayPalette::builtin(scheme).ok())?;
                    Some((w, h, scheme, pal))
                })
            }
        } else {
            None
        };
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
                    exposure: req.exposure,
                    saturation: req.saturation,
                    tone_map_knee: req.tone_map_knee,
                    auto_contrast: req.auto_contrast,
                    gamma: req.gamma,
                    shadow_boost: req.shadow_boost,
                    highlight_compress: req.highlight_compress,
                    vibrance: req.vibrance,
                    sharpen: req.sharpen,
                    matte_px: req.matte_px,
                    algorithm: req.algorithm.clone(),
                },
            )
        });

        let mut transport = BleLinkTransport { link: self.clone() };
        let panel_hint = (req.width > 0 && req.height > 0).then_some((req.width, req.height));
        let cached_snapshot = device_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_snapshot(&target_id);
        let mut was_fresh_probe = false;
        let ProbeOutput {
            coord,
            dev,
            caller,
            clock,
            snap,
            config_read_ok,
        } = if let Some(cached) = cached_snapshot {
            cached_probe_output(&req.device_key, panel_hint, cached)?
        } else {
            was_fresh_probe = true;
            match run_probe_phase(&req.device_key, panel_hint, &mut transport, &cancel_flag).await?
            {
                ProbeResult::Completed(out) => *out,
                ProbeResult::Cancelled => {
                    return Ok(cancelled_ble_report(&req, self, false, 0, 0, 0, 0));
                }
            }
        };

        let (panel_w, panel_h) = snap.panel.unwrap_or((req.width, req.height));
        let probed_scheme = resolve_probed_scheme(&snap, req.color_scheme_wire);
        if panel_w > 0 && panel_h > 0 {
            crate::prepare::cache_session_probe_result(
                &route_alias,
                config_read_ok,
                (panel_w, panel_h),
                probed_scheme,
                &snap,
                was_fresh_probe,
            );
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.active_panel_width = panel_w;
            inner.active_panel_height = panel_h;
            inner.active_color_scheme_wire = probed_scheme as u8;
            inner.emit_progress("probing", 0.20, 0, 0, 0);
        }
        let (att_mtu, max_write_value, max_write_nr_value) = self.limits_snapshot();

        let prep_input = crate::prepare::UploadPreparationInput {
            job_id: req.job_id,
            route_alias: route_alias.clone(),
            width_hint: req.width,
            height_hint: req.height,
            color_scheme_wire: req.color_scheme_wire,
            drive_mode: req.drive_mode,
            source: crate::prepare::UploadImageSource::from_parts(
                req.fixture_name.clone(),
                req.rgba.clone(),
                req.encoded_image.clone(),
            ),
            settings: crate::prepare::UploadImageSettings {
                rotation_deg: req.rotation_deg,
                fit_mode: req.fit_mode.clone(),
                contrast: req.contrast,
                exposure: req.exposure,
                saturation: req.saturation,
                tone_map_knee: req.tone_map_knee,
                auto_contrast: req.auto_contrast,
                gamma: req.gamma,
                shadow_boost: req.shadow_boost,
                highlight_compress: req.highlight_compress,
                vibrance: req.vibrance,
                sharpen: req.sharpen,
                matte_px: req.matte_px,
                algorithm: req.algorithm.clone(),
                refresh_mode: req.refresh_mode.clone(),
            },
        };
        let req_ref = &req;
        let prepared = crate::prepare::prepare_upload_request_async(
            &prep_input,
            Some(&snap),
            (panel_w, panel_h),
            probed_scheme,
            config_read_ok,
            |pw, ph, scheme, palette| async move {
                if let Some(name) = req_ref.fixture_name.as_deref() {
                    return load_named_fixture(name);
                }
                let palette_sha256 = palette.provenance().sha256;
                match speculative_task.take() {
                    Some(task) if task.matches(pw, ph, scheme, palette_sha256) => {
                        self.inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .emit_progress("dithering", 0.22, 0, 0, 0);
                        task.wait().await
                    }
                    _ => {
                        self.inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .emit_progress("dithering", 0.22, 0, 0, 0);
                        spawn_dither_task(
                            pw,
                            ph,
                            scheme,
                            palette,
                            DitherInput {
                                rgba: req_ref.rgba.clone(),
                                encoded_image: req_ref.encoded_image.clone(),
                                rotation_deg: req_ref.rotation_deg,
                                fit_mode: req_ref.fit_mode.clone(),
                                contrast: req_ref.contrast,
                                exposure: req_ref.exposure,
                                saturation: req_ref.saturation,
                                tone_map_knee: req_ref.tone_map_knee,
                                auto_contrast: req_ref.auto_contrast,
                                gamma: req_ref.gamma,
                                shadow_boost: req_ref.shadow_boost,
                                highlight_compress: req_ref.highlight_compress,
                                vibrance: req_ref.vibrance,
                                sharpen: req_ref.sharpen,
                                matte_px: req_ref.matte_px,
                                algorithm: req_ref.algorithm.clone(),
                            },
                        )
                        .wait()
                        .await
                    }
                }
            },
        )
        .await?;

        // Resolve live BLE route budget strictly at send time (`OD-170`).
        let live_ble_payload = max_write_nr_value.max(max_write_value).max(20) as usize;
        let live_budget =
            crate::cache::RouteBudget::resolve(crate::cache::RouteKindTag::Ble, live_ble_payload)?;
        let send_req = crate::cache::SendRequest::bind_route(
            prepared.target_id().clone(),
            prepared,
            live_budget,
        );
        let frame = send_req.prepared().frame();
        let raw_bytes = send_req.prepared().raw_bytes();
        let upload_plan = send_req.prepared().upload_plan();
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.active_panel_width = frame.width;
            inner.active_panel_height = frame.height;
            inner.active_color_scheme_wire = frame.scheme as u8;
        }

        self.reset_attempt_metrics();
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.job_id = req.job_id;
            inner.expected_total_bytes = 0;
            inner.reset_wire_payload_for_start();
            inner.emit_progress("uploading", 0.25, 0, 0, 0);
        }

        let auth = crate::cache::build_bridge_authenticator(dev, &req.device_key);
        let require_auth = auth.device_requires_auth(dev);
        let auth_transport =
            VaultAuthTransport::new(transport.clone(), auth.auth_handle(), live_ble_payload);
        let (display, mut driver) = Display::new(dev, caller, coord, auth, auth_transport, clock);
        driver.set_require_auth(require_auth);
        if let BridgeUploadPlan::PartialWithFallback {
            etag, ref before, ..
        } = *upload_plan
        {
            driver.seed_verified_baseline(etag, before.clone());
        }

        let update_res = match select2(
            driver.run(),
            Some(async {
                match *upload_plan {
                    BridgeUploadPlan::PartialWithFallback {
                        ref before,
                        drive_mode,
                        fallback_drive_mode,
                        supports_partial,
                        ..
                    } => {
                        let partial_res = match Diff::between(before, frame) {
                            Ok(diff) => match display
                                .submit(
                                    UpdateKind::Partial,
                                    diff,
                                    UpdateOptions {
                                        drive_mode,
                                        ..UpdateOptions::default()
                                    },
                                )
                                .await
                            {
                                Ok(job) => {
                                    await_ble_upload_job(self, &display, job, &cancel_flag).await
                                }
                                Err(e) => Err(e),
                            },
                            Err(e) => Err(e),
                        };
                        match partial_res {
                            Ok(out) => Ok(out),
                            Err(UpdateError::Cancelled) => Err(UpdateError::Cancelled),
                            Err(_) => {
                                device_cache()
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .invalidate_baseline(send_req.target_id());
                                let job = display
                                    .submit(
                                        UpdateKind::Full,
                                        frame,
                                        UpdateOptions {
                                            drive_mode: fallback_drive_mode,
                                            establish_baseline: supports_partial,
                                            ..UpdateOptions::default()
                                        },
                                    )
                                    .await?;
                                await_ble_upload_job(self, &display, job, &cancel_flag).await
                            }
                        }
                    }
                    BridgeUploadPlan::Single {
                        kind,
                        drive_mode,
                        establish_baseline,
                    } => {
                        let job = if let Some(encoding) = send_req.prepared().multipass().cloned() {
                            display
                                .submit(
                                    kind,
                                    od_host::update::MultipassFrame {
                                        frame: frame.clone(),
                                        encoding,
                                    },
                                    UpdateOptions {
                                        drive_mode,
                                        establish_baseline,
                                        ..UpdateOptions::default()
                                    },
                                )
                                .await?
                        } else {
                            display
                                .submit(
                                    kind,
                                    frame,
                                    UpdateOptions {
                                        drive_mode,
                                        establish_baseline,
                                        ..UpdateOptions::default()
                                    },
                                )
                                .await?
                        };
                        await_ble_upload_job(self, &display, job, &cancel_flag).await
                    }
                }
            }),
        )
        .await
        {
            Select2::First(()) => Err(UpdateError::Transport("driver exited".to_owned())),
            Select2::Second(res) => res,
        };

        let actually_compressed = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .actually_compressed;
        let metrics = self.metrics_snapshot();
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
                device_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .record_upload_outcome(send_req.target_id(), frame, &out);
                self.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .emit_terminal_progress("completed", raw_bytes);
                Ok(TransferSessionReport {
                    job_id: req.job_id,
                    connection_id: 1,
                    device_key: req.device_key,
                    simulated: req.simulated,
                    att_mtu,
                    max_write_value,
                    max_write_nr_value,
                    config_read_ok: send_req.prepared().config_read_ok(),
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
                self.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .emit_terminal_progress("cancelled", raw_bytes);
                Ok(cancelled_ble_report(
                    &req,
                    self,
                    config_read_ok,
                    frame.width,
                    frame.height,
                    frame.scheme as u8,
                    raw_bytes,
                ))
            }
            Err(UpdateError::UncertainOutcome(reason)) => {
                self.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .emit_terminal_progress("uncertain", raw_bytes);
                Ok(TransferSessionReport {
                    job_id: req.job_id,
                    connection_id: 1,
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
                    outcome: "uncertain".to_owned(),
                    writes: metrics.image_writes as u64,
                    retransmissions: 0,
                    raw_bytes,
                    encoded_bytes: metrics.encoded_bytes as u64,
                    transfer_us,
                    refresh_us,
                    e2e_us,
                    error: Some(reason),
                })
            }
            Err(err) => {
                if crate::cache::should_invalidate_cache_for_upload_error(&err) {
                    device_cache()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .invalidate_for_reboot(send_req.target_id());
                }
                self.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .emit_terminal_progress("error", raw_bytes);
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
                Ok(TransferSessionReport {
                    job_id: req.job_id,
                    connection_id: 1,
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
}

#[cfg(not(target_arch = "wasm32"))]
struct BleSec2FrameLink {
    transport: BleLinkTransport,
    cancel_flag: Arc<AtomicBool>,
    connected: bool,
    device_id: DeviceId,
    handle: ConnectionHandle,
    generation: ConnectionGeneration,
    next_write_id: u64,
    rx_queue: VecDeque<Vec<u8>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl BleSec2FrameLink {
    fn new(link: BleLinkHandle, cancel_flag: Arc<AtomicBool>) -> Self {
        Self {
            transport: BleLinkTransport { link },
            cancel_flag,
            connected: false,
            device_id: DeviceId(1),
            handle: ConnectionHandle(1),
            generation: ConnectionGeneration(1),
            next_write_id: 1,
            rx_queue: VecDeque::new(),
        }
    }

    async fn next_event_with_timeout(&mut self) -> Result<CoordinatorEvent, String> {
        let timeout = Duration::from_millis(BLE_TIMEOUT_BUDGET.upload_inactivity_timeout_ms);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.cancel_flag.load(Ordering::SeqCst) {
                return Err("cancelled".to_owned());
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err("BLE SEC2 claim timed out waiting for tag response.".to_owned());
            }
            let step = remaining.min(Duration::from_millis(50));
            match tokio::time::timeout(step, self.transport.next_event()).await {
                Ok(Some(ev)) => return Ok(ev),
                Ok(None) => return Err("BLE transport closed during SEC2 claim.".to_owned()),
                Err(_) => continue,
            }
        }
    }

    async fn ensure_connected(&mut self) -> Result<(), String> {
        if self.connected {
            return Ok(());
        }
        if self.cancel_flag.load(Ordering::SeqCst) {
            return Err("cancelled".to_owned());
        }
        self.transport
            .dispatch(
                vec![CoordinatorEffect::Connect {
                    device_id: self.device_id,
                    route_id: od_host::coordinator::types::RouteId(1),
                    route_kind: RouteKind::Ble {
                        peripheral_id: "ble-claim".to_owned(),
                        address: None,
                    },
                    generation: self.generation,
                }],
                0,
            )
            .await;
        loop {
            match self.next_event_with_timeout().await? {
                CoordinatorEvent::Connected {
                    handle, generation, ..
                } => {
                    self.handle = handle;
                    self.generation = generation;
                    self.connected = true;
                    return Ok(());
                }
                CoordinatorEvent::ConnectFailed { reason, .. } => {
                    return Err(format!("BLE connect failed during SEC2 claim: {reason}"));
                }
                CoordinatorEvent::Disconnected { .. } => {
                    return Err("BLE link disconnected before SEC2 claim.".to_owned());
                }
                CoordinatorEvent::Notification { frame, .. } => {
                    self.rx_queue.push_back(frame);
                }
                _ => continue,
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl od_host::sec2_client::Sec2FrameLink for BleSec2FrameLink {
    async fn send_frame(&mut self, frame: &[u8]) -> Result<(), String> {
        self.ensure_connected().await?;
        if self.cancel_flag.load(Ordering::SeqCst) {
            return Err("cancelled".to_owned());
        }
        let wid = WriteId(self.next_write_id);
        self.next_write_id = self.next_write_id.wrapping_add(1).max(1);
        self.transport
            .dispatch(
                vec![CoordinatorEffect::Transmit {
                    device_id: self.device_id,
                    handle: self.handle,
                    generation: self.generation,
                    write_id: wid,
                    frame: frame.to_vec(),
                }],
                0,
            )
            .await;
        // Wait for GATT WriteCompleted before transmitting the next fragment so
        // BleAdapterSession's single in-flight write invariant is respected.
        loop {
            match self.next_event_with_timeout().await? {
                CoordinatorEvent::WriteCompleted { write_id, .. } if write_id == wid => {
                    return Ok(());
                }
                CoordinatorEvent::WriteFailed {
                    write_id, reason, ..
                } if write_id == wid => {
                    return Err(format!("BLE write failed during SEC2 claim: {reason}"));
                }
                CoordinatorEvent::Notification { frame, .. } => {
                    self.rx_queue.push_back(frame);
                }
                CoordinatorEvent::Disconnected { .. } => {
                    return Err("BLE link disconnected during SEC2 claim.".to_owned());
                }
                _ => continue,
            }
        }
    }

    async fn recv_frame(&mut self) -> Result<Vec<u8>, String> {
        if let Some(frame) = self.rx_queue.pop_front() {
            return Ok(frame);
        }
        self.ensure_connected().await?;
        loop {
            match self.next_event_with_timeout().await? {
                CoordinatorEvent::Notification { frame, .. } => return Ok(frame),
                CoordinatorEvent::Disconnected { .. } => {
                    return Err("BLE link disconnected during SEC2 claim.".to_owned());
                }
                CoordinatorEvent::WriteFailed { reason, .. } => {
                    return Err(format!("BLE write failed during SEC2 claim: {reason}"));
                }
                _ => continue,
            }
        }
    }
}

#[derive(Clone)]
struct BleLinkTransport {
    link: BleLinkHandle,
}

impl AsyncTransport for BleLinkTransport {
    async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, _now_ms: u64) {
        for eff in effects {
            match eff {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    generation,
                    ..
                } => {
                    let mut inner = self.link.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if inner.physically_disconnected {
                        inner.push_event(CoordinatorEvent::ConnectFailed {
                            device_id,
                            route_id,
                            generation,
                            kind: od_host::coordinator::types::ConnectFailureKind::Transport,
                            reason: "physical_link_disconnected".to_owned(),
                        });
                        continue;
                    }
                    if inner.session.is_none() {
                        let mut sess = BleAdapterSession::new(
                            BleConnectionId(1),
                            inner.disc,
                            inner.limits,
                            false,
                            4,
                        );
                        let _ = sess.install_listener();
                        let _ = sess.finish_subscribe(Ok(()));
                        inner.session = Some(sess);
                        inner.session_epoch = inner.session_epoch.wrapping_add(1).max(1);
                    }
                    inner.pending_writes.clear();
                    inner.device_id = device_id;
                    inner.handle = ConnectionHandle(1);
                    inner.generation = generation;
                    inner.push_event(CoordinatorEvent::Connected {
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
                    let mut inner = self.link.inner.lock().unwrap_or_else(|e| e.into_inner());
                    inner.session_epoch = inner.session_epoch.wrapping_add(1).max(1);
                    inner.pending_writes.clear();
                    if let Some(mut sess) = inner.session.take() {
                        let _ = sess.retire("disconnected");
                    }
                    inner.push_event(CoordinatorEvent::Disconnected {
                        device_id,
                        handle,
                        generation,
                    });
                }
                CoordinatorEffect::CancelConnect { .. } => {
                    let mut inner = self.link.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(mut sess) = inner.session.take() {
                        let _ = sess.retire("connect_cancelled");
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
                    let mut inner = self.link.inner.lock().unwrap_or_else(|e| e.into_inner());
                    let elapsed_us = inner.elapsed_us();
                    let op = frame.get(1).copied().map(u32::from).unwrap_or(0);
                    let is_image_data =
                        matches!(op, wire::CMD_DIRECT_WRITE_DATA | wire::CMD_PIPE_WRITE_DATA);
                    if is_write_start_op(op) {
                        inner.reset_wire_payload_for_start();
                    }
                    if op == wire::CMD_PIPE_WRITE_START && frame.len() >= 4 {
                        inner.actually_compressed =
                            (frame[3] & (wire::PIPE_FLAG_COMPRESSED as u8)) != 0;
                    } else if op == wire::CMD_DIRECT_WRITE_START {
                        inner.actually_compressed = frame.len() >= 6;
                    }
                    if inner.metrics.first_write_us.is_none() && is_image_data {
                        inner.metrics.first_write_us = Some(elapsed_us);
                    }
                    if is_image_data {
                        inner.metrics.image_writes += 1;
                        inner.metrics.encoded_bytes += frame.len();
                        inner.metrics.last_data_submit_us = Some(elapsed_us);
                    }
                    inner.metrics.record_command(CommandTimingEvent {
                        offset_us: elapsed_us,
                        dir: "tx",
                        label: opcode_label("tx", &frame),
                        bytes: frame.len(),
                    });

                    let write_res = match inner.session.as_mut() {
                        Some(sess) => {
                            let mode = if is_image_data && sess.props().write_without_response {
                                BleWriteMode::WithoutResponse
                            } else if sess.props().write {
                                BleWriteMode::WithResponse
                            } else {
                                BleWriteMode::WithoutResponse
                            };
                            sess.begin_write(mode, &frame).map(|tok| (tok, mode))
                        }
                        None => {
                            inner.push_event(CoordinatorEvent::WriteFailed {
                                device_id,
                                handle,
                                generation,
                                write_id,
                                reason: "gatt not ready".to_owned(),
                            });
                            continue;
                        }
                    };

                    let tx_to_send = match write_res {
                        Ok((tok, mode)) => {
                            let link_tok = inner.next_link_write_token;
                            inner.next_link_write_token =
                                inner.next_link_write_token.wrapping_add(1).max(1);
                            let epoch = inner.session_epoch;
                            inner
                                .pending_writes
                                .insert(link_tok, (epoch, tok, write_id));
                            inner.tx_sink.as_ref().map(|sink| {
                                (
                                    Arc::clone(sink),
                                    BleTxCommand {
                                        write_token: link_tok,
                                        with_response: mode == BleWriteMode::WithResponse,
                                        data: frame,
                                    },
                                )
                            })
                        }
                        Err(err) => {
                            inner.push_event(CoordinatorEvent::WriteFailed {
                                device_id,
                                handle,
                                generation,
                                write_id,
                                reason: err.to_string(),
                            });
                            None
                        }
                    };
                    drop(inner);
                    if let Some((sink, cmd)) = tx_to_send {
                        sink(cmd);
                    }
                }
                _ => {}
            }
        }
    }

    async fn next_event(&mut self) -> Option<CoordinatorEvent> {
        struct NextEv {
            inner: Arc<Mutex<BleLinkInner>>,
        }
        impl Future for NextEv {
            type Output = Option<CoordinatorEvent>;
            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ev) = inner.events.pop_front() {
                    Poll::Ready(Some(ev))
                } else {
                    inner.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        }
        NextEv {
            inner: Arc::clone(&self.link.inner),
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
    exposure: f32,
    saturation: f32,
    tone_map_knee: f32,
    auto_contrast: bool,
    gamma: Option<f64>,
    shadow_boost: Option<f64>,
    highlight_compress: Option<f64>,
    vibrance: Option<f64>,
    sharpen: Option<f64>,
    matte_px: Option<u16>,
    algorithm: String,
}

/// Resolve validated multi-pass `(frame_scheme, MultipassEncoding)` via `od-host` SSOT.
pub(crate) fn resolve_multipass_encoding(
    snap: &od_host::coordinator::types::DeviceSnapshot,
    mode_idx: u8,
) -> Option<(ColorScheme, od_host::update::MultipassEncoding)> {
    od_host::update::MultipassEncoding::from_snapshot(snap, mode_idx)
}

pub(crate) fn resolve_device_palette_for_mode(
    device_key: &str,
    snap_opt: Option<&od_host::coordinator::types::DeviceSnapshot>,
    scheme: ColorScheme,
    drive_mode: Option<u8>,
) -> Result<DisplayPalette, String> {
    if let (Some(snap), Some(mode_idx)) = (snap_opt, drive_mode) {
        if resolve_multipass_encoding(snap, mode_idx).is_some() {
            if let Some(cal) = snap.calibrations.iter().find(|c| c.mode_index == mode_idx) {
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
                return DisplayPalette::from_multipass_calibration(
                    format!("device-0xb0:{device_key}:mode{mode_idx}"),
                    scheme,
                    cal.measured,
                    &entries,
                )
                .map_err(|e| e.to_string());
            }
        }
    }
    let calibrations = snap_opt.map(|s| s.calibrations.as_slice()).unwrap_or(&[]);
    resolve_device_palette(device_key, scheme, drive_mode, calibrations)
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

fn dither_upload_input(
    panel_w: u16,
    panel_h: u16,
    scheme: ColorScheme,
    palette: &DisplayPalette,
    input: &DitherInput,
) -> Result<IndexedFrame, String> {
    let source = crate::prepare::UploadImageSource::from_parts(
        None,
        input.rgba.clone(),
        input.encoded_image.clone(),
    );
    let settings = crate::prepare::UploadImageSettings {
        rotation_deg: input.rotation_deg,
        fit_mode: input.fit_mode.clone(),
        contrast: input.contrast,
        exposure: input.exposure,
        saturation: input.saturation,
        tone_map_knee: input.tone_map_knee,
        auto_contrast: input.auto_contrast,
        gamma: input.gamma,
        shadow_boost: input.shadow_boost,
        highlight_compress: input.highlight_compress,
        vibrance: input.vibrance,
        sharpen: input.sharpen,
        matte_px: input.matte_px,
        algorithm: input.algorithm.clone(),
        refresh_mode: "full".to_owned(),
    };
    crate::prepare::dither_upload_source(panel_w, panel_h, scheme, palette, &source, &settings)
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
        let res = dither_upload_input(panel_w, panel_h, scheme, &palette, &input);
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

fn init_ble_coordinator(
    device_key: &str,
    panel_hint: Option<(u16, u16)>,
    clock: &WallAsyncClock,
) -> Result<(Coordinator<MemoryStorage>, DeviceId, CallerId), String> {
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
    Ok((coord, dev, CallerId::new("od-bridge-ble")))
}

/// Builds a ready-to-upload [`ProbeOutput`] from a cached [`DeviceSnapshot`],
/// skipping both `ReadIdent` and `ReadConfig` over BLE (`OD-154`).
fn cached_probe_output(
    device_key: &str,
    panel_hint: Option<(u16, u16)>,
    cached_snap: od_host::coordinator::types::DeviceSnapshot,
) -> Result<ProbeOutput, String> {
    let clock = WallAsyncClock::new();
    let (mut coord, dev, caller) = init_ble_coordinator(device_key, panel_hint, &clock)?;
    coord.seed_cached_snapshot(dev, &cached_snap);
    Ok(ProbeOutput {
        coord,
        dev,
        caller,
        clock,
        snap: cached_snap,
        config_read_ok: true,
    })
}

async fn run_probe_phase(
    device_key: &str,
    panel_hint: Option<(u16, u16)>,
    transport: &mut BleLinkTransport,
    cancel_flag: &AtomicBool,
) -> Result<ProbeResult, String> {
    let mut clock = WallAsyncClock::new();
    let (mut coord, dev, caller) = init_ble_coordinator(device_key, panel_hint, &clock)?;

    let mut auth = crate::cache::build_bridge_authenticator(dev, device_key);
    let permissions = CallerPermissions {
        require_auth: auth.device_requires_auth(dev),
        ..CallerPermissions::default()
    };
    let mut auth_transport = VaultAuthTransport::new(transport.clone(), auth.auth_handle(), 244);
    let ident_job = coord
        .submit_job(
            clock.now_ms(),
            caller.clone(),
            permissions,
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadIdent,
        )
        .map_err(|e| format!("ReadIdent submit failed: {e:?}"))?;
    let cfg_job = coord
        .submit_job(
            clock.now_ms(),
            caller.clone(),
            permissions,
            dev,
            RouteSelection::Automatic,
            JobSpec::ReadConfig,
        )
        .map_err(|e| format!("ReadConfig submit failed: {e:?}"))?;

    let mut ident_done: Option<TerminalOutcome> = None;
    let mut cfg_done: Option<TerminalOutcome> = None;
    let mut pending_event: Option<od_host::coordinator::CoordinatorEvent> = None;
    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            let _ = transport
                .link
                .on_disconnected("cancelled_during_probe".to_owned());
            return Ok(ProbeResult::Cancelled);
        }
        let now_ms = clock.now_ms();
        let turn = coord.step_turn(now_ms, pending_event.take(), &mut auth);
        let eff = turn.effects.into_vec();
        if !eff.is_empty() {
            auth_transport.dispatch(eff, now_ms).await;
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
        let sleep_fut = match turn.next_wake {
            od_host::coordinator::WakePlan::Ready => continue,
            od_host::coordinator::WakePlan::WaitUntil(d) => Some(clock.sleep_until(d)),
            od_host::coordinator::WakePlan::Parked => None,
        };
        match select2(auth_transport.next_event(), sleep_fut).await {
            Select2::First(Some(ev)) => {
                pending_event = Some(ev);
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
    let ident_read_ok = matches!(ident_done, Some(TerminalOutcome::Completed(_)));
    let config_read_ok = matches!(cfg_done, Some(TerminalOutcome::Completed(_)));
    if !ident_read_ok && !config_read_ok && snap.panel.is_none() && panel_hint.is_none() {
        return Err(format!(
            "BLE probe failed: ident={ident_done:?}, config={cfg_done:?}"
        ));
    }
    Ok(ProbeResult::Completed(Box::new(ProbeOutput {
        coord,
        dev,
        caller,
        clock,
        snap,
        config_read_ok,
    })))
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

#[cfg(test)]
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

fn drain_ble_upload_progress(link: &BleLinkHandle, display: &Display) {
    let new_events = display.drain_events();
    if new_events.is_empty() {
        return;
    }
    let mut latest_progress: Option<(u64, u64, u64)> = None;
    for ev in &new_events {
        if let od_host::update::UpdateEventKind::Progress {
            units: od_host::update::UpdateProgressUnits::Bytes,
            sent,
            completed,
            total: Some(total_bytes),
        } = ev.kind
        {
            if total_bytes > 0 {
                latest_progress = Some((sent, completed, total_bytes));
            }
        }
    }
    if let Some((sent, completed, total_bytes)) = latest_progress {
        let mut inner = link.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.expected_total_bytes = total_bytes;
        if inner.metrics.end_ack_us.is_none() {
            let (stage, frac, s, a, denom) = upload_progress_phase(sent, completed, total_bytes);
            inner.last_sent_bytes = s;
            inner.last_acked_bytes = a;
            inner.emit_progress(stage, frac, s, a, denom);
        }
    }
}

async fn await_ble_upload_job(
    link: &BleLinkHandle,
    display: &Display,
    job: od_host::update::UpdateJob,
    cancel_flag: &AtomicBool,
) -> Result<od_host::update::UpdateOutcome, UpdateError> {
    loop {
        drain_ble_upload_progress(link, display);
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
            Select2::First(out) => {
                drain_ble_upload_progress(link, display);
                return out;
            }
            Select2::Second(()) => {}
        }
    }
}

pub(crate) enum BridgeUploadPlan {
    PartialWithFallback {
        etag: u32,
        before: IndexedFrame,
        drive_mode: Option<u8>,
        fallback_drive_mode: Option<u8>,
        supports_partial: bool,
    },
    Single {
        kind: UpdateKind,
        drive_mode: Option<u8>,
        establish_baseline: bool,
    },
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
                let (frame_scheme, _) =
                    resolve_multipass_encoding(snap, mode_idx).ok_or_else(|| {
                        format!(
                            "multi-pass drive mode '{}' ({} passes) is missing a valid 0xB0 calibration",
                            mode.name, mode.passes
                        )
                    })?;
                return Ok((frame_scheme, Some(mode_idx)));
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
) -> ProbedDisplayConfig {
    let drive_modes = snap
        .drive_modes
        .iter()
        .map(|m| DisplayDriveMode {
            mode_index: m.mode_index,
            name: m.name.clone(),
            color_scheme_wire: m.color_scheme,
            passes: m.passes,
            supported: (m.passes == 1
                && ColorScheme::from_display_config(m.color_scheme).is_some())
                || resolve_multipass_encoding(snap, m.mode_index).is_some(),
        })
        .collect();
    let meta = snap.config_metadata.as_ref();
    ProbedDisplayConfig {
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
        capacity_estimator_wire: meta.and_then(|m| m.capacity_estimator_wire),
        power_mode_wire: meta.and_then(|m| m.power_mode_wire),
    }
}

pub fn ble_get_cached_tag_config(device_key: String) -> Option<ProbedDisplayConfig> {
    let target =
        crate::cache::PhysicalTargetId::canonicalize(&crate::cache::RouteAlias::new(&device_key));
    device_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .lookup_config(&target)
}

pub(crate) fn remap_gray4_pixels(pixels: &mut [u8], target_map: [u8; 4]) {
    const INV_DEFAULT: [u8; 4] = [3, 1, 2, 0];
    for p in pixels.iter_mut() {
        let code = target_map[usize::from(*p & 0x03)];
        *p = INV_DEFAULT[usize::from(code & 0x03)];
    }
}

fn cancelled_ble_report(
    req: &BleUploadSessionRequest,
    link: &BleLinkHandle,
    config_read_ok: bool,
    panel_width: u16,
    panel_height: u16,
    color_scheme_wire: u8,
    raw_bytes: u64,
) -> TransferSessionReport {
    let (att_mtu, max_write_value, max_write_nr_value) = link.limits_snapshot();
    let actually_compressed = link
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .actually_compressed;
    let metrics = link.metrics_snapshot();
    TransferSessionReport {
        job_id: req.job_id,
        connection_id: 1,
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

pub(crate) fn synthetic_panel_rgba(width: u16, height: u16) -> Vec<u8> {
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
                    let cfg = build_min_config_with_modes(
                        width,
                        height,
                        color_scheme,
                        transmission_modes,
                    );
                    let mut rsp = vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0];
                    rsp.extend_from_slice(&cfg);
                    assert!(link.on_notification(rsp));
                    assert!(link.on_write_complete(cmd.write_token, None));
                    return;
                }
                let mut reply = [0u8; 64];
                if matches!(
                    op,
                    wire::CMD_PIPE_WRITE_START
                        | wire::CMD_PIPE_WRITE_DATA
                        | wire::CMD_PIPE_WRITE_END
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
        let probed =
            futures::executor::block_on(probe_link.probe(401, Arc::clone(&cancel))).unwrap();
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
        let target =
            crate::cache::PhysicalTargetId::canonicalize(&crate::cache::RouteAlias::new(&key));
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
        let probed =
            futures::executor::block_on(probe_link.probe(501, Arc::clone(&cancel))).unwrap();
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
        let upload_link =
            BleLinkHandle::create(key, true, true, true, Some(247), None, None).unwrap();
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

        let target =
            crate::cache::PhysicalTargetId::canonicalize(&crate::cache::RouteAlias::new(&key));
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
}
