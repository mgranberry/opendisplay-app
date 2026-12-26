//! Optional desktop `btleplug` backend for OD-31 Milestone 2 (`--features ble-btleplug`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};
use std::time::Duration;

use btleplug::api::{
    Central, CentralEvent, CharPropFlags, Characteristic, Manager as _, Peripheral as _,
    ScanFilter, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral};
use od_proto::generated::wire_constants as wire;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

use crate::coordinator::types::{
    ConnectFailureKind, ConnectionGeneration, ConnectionHandle, CoordinatorEffect,
    CoordinatorEvent, DeviceId, WriteId,
};
use crate::lan::SystemAsyncClock;
use crate::report::{opcode_label, CommandTimingEvent, TransportMetrics};
use crate::update::{AsyncClock, AsyncTransport};

use super::contract::{
    discover_opendisplay_characteristic, BleAdapterSession, BleAdvertisementInput,
    BleCharacteristicCandidate, BleCharacteristicProps, BleConnectionId, BleDeviceKey,
    BleManufacturerPayload, BleMtuLimits, BleNormalizedAdvertisement, BleScanTracker, BleWriteMode,
    BleWriteToken, ScanGeneration, OPENDISPLAY_CHAR_UUID_16, OPENDISPLAY_SERVICE_UUID_16,
};

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn uuid_to_16(bytes: &[u8; 16]) -> Option<u16> {
    // Standard Bluetooth SIG base UUID: 0000XXXX-0000-1000-8000-00805F9B34FB
    if bytes[0..2] == [0x00, 0x00]
        && bytes[4..16]
            == [
                0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x80, 0x5f, 0x9b, 0x34, 0xfb,
            ]
    {
        Some(u16::from_be_bytes([bytes[2], bytes[3]]))
    } else {
        None
    }
}

async fn select_adapter(
    manager: &Manager,
    adapter_filter: Option<&str>,
) -> Result<Adapter, String> {
    let adapters = manager
        .adapters()
        .await
        .map_err(|e| format!("btleplug adapters: {e}"))?;
    if adapters.is_empty() {
        return Err("no BLE adapter found".to_string());
    }
    let Some(filter) = adapter_filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return adapters
            .into_iter()
            .next()
            .ok_or_else(|| "no BLE adapter found".to_string());
    };
    if let Ok(idx) = filter.parse::<usize>() {
        return adapters
            .into_iter()
            .nth(idx)
            .ok_or_else(|| format!("BLE adapter index {idx} not found"));
    }
    let needle = filter.to_ascii_lowercase();
    for adapter in adapters {
        let info = adapter.adapter_info().await.unwrap_or_default();
        if info.to_ascii_lowercase().contains(&needle) {
            return Ok(adapter);
        }
    }
    Err(format!("no BLE adapter matching '{filter}' found"))
}

async fn ingest_peripheral(
    p: &Peripheral,
    scan_gen: ScanGeneration,
    tracker: &mut BleScanTracker,
) -> bool {
    let Ok(Some(props)) = p.properties().await else {
        return false;
    };
    let key = BleDeviceKey(p.id().to_string());
    let svc_16: Vec<u16> = props
        .services
        .iter()
        .filter_map(|u| uuid_to_16(u.as_bytes()))
        .collect();
    let msd_items: Vec<BleManufacturerPayload<'_>> = props
        .manufacturer_data
        .iter()
        .map(|(&cid, bytes)| BleManufacturerPayload::Separated {
            company_id: cid,
            payload: bytes.as_slice(),
        })
        .collect();
    let mac_hint = Some(props.address.into_inner());
    let input = BleAdvertisementInput {
        device_key: key,
        scan_generation: scan_gen,
        local_name: props.local_name,
        service_uuids_16: &svc_16,
        manufacturer_data: &msd_items,
        mac_hint,
        rssi: props.rssi,
    };
    tracker.ingest(&input).unwrap_or(false)
}

fn parse_mac_bytes(s: &str) -> Option<[u8; 6]> {
    let clean: Vec<u8> = s.bytes().filter(|&b| b != b':' && b != b'-').collect();
    if clean.len() != 12 {
        return None;
    }
    let mut mac = [0u8; 6];
    let (pairs, _) = clean.as_chunks::<2>();
    for (dst, pair) in mac.iter_mut().zip(pairs) {
        let hex = core::str::from_utf8(pair).ok()?;
        *dst = u8::from_str_radix(hex, 16).ok()?;
    }
    Some(mac)
}

async fn peripheral_matches(p: &Peripheral, target: &str) -> bool {
    if p.id().to_string() == target {
        return true;
    }
    let Ok(Some(props)) = p.properties().await else {
        return false;
    };
    if let Some(target_mac) = parse_mac_bytes(target) {
        if props.address.into_inner() == target_mac {
            return true;
        }
    }
    props.local_name.as_deref() == Some(target)
}

async fn find_unique_match(
    peripherals: &[Peripheral],
    target: &str,
) -> Result<Option<Peripheral>, String> {
    let mut matches = Vec::new();
    for p in peripherals {
        if peripheral_matches(p, target).await {
            matches.push(p.clone());
        }
    }
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches.remove(0))),
        _ => {
            let mut ids = Vec::with_capacity(matches.len());
            for p in &matches {
                ids.push(p.id().to_string());
            }
            Err(format!(
                "ambiguous BLE target '{target}' matched multiple peripherals: {}",
                ids.join(", ")
            ))
        }
    }
}

/// Scans for OpenDisplay BLE peripherals using `btleplug` event stream and normalizes them
/// through [`BleScanTracker`].
pub fn scan_btleplug(
    timeout_ms: u64,
    adapter_filter: Option<&str>,
) -> Result<Vec<BleNormalizedAdvertisement>, String> {
    let rt = Runtime::new().map_err(|e| format!("tokio runtime: {e}"))?;
    rt.block_on(async move {
        let manager = Manager::new()
            .await
            .map_err(|e| format!("btleplug manager: {e}"))?;
        let adapter = select_adapter(&manager, adapter_filter).await?;
        let mut events = adapter
            .events()
            .await
            .map_err(|e| format!("btleplug adapter events: {e}"))?;

        adapter
            .start_scan(ScanFilter::default())
            .await
            .map_err(|e| format!("btleplug start_scan: {e}"))?;

        let mut tracker = BleScanTracker::default();
        let scan_gen = tracker.start_scan();
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(timeout_ms.clamp(200, 60_000));

        while let Ok(Some(ev)) = tokio::time::timeout_at(
            deadline,
            std::future::poll_fn(|cx| events.as_mut().poll_next(cx)),
        )
        .await
        {
            let pid = match ev {
                CentralEvent::DeviceDiscovered(id)
                | CentralEvent::DeviceUpdated(id)
                | CentralEvent::ManufacturerDataAdvertisement { id, .. }
                | CentralEvent::ServicesAdvertisement { id, .. } => Some(id),
                _ => None,
            };
            if let Some(id) = pid {
                if let Ok(p) = adapter.peripheral(&id).await {
                    let _ = ingest_peripheral(&p, scan_gen, &mut tracker).await;
                }
            }
        }

        let _ = adapter.stop_scan().await;
        if let Ok(peripherals) = adapter.peripherals().await {
            for p in peripherals {
                let _ = ingest_peripheral(&p, scan_gen, &mut tracker).await;
            }
        }
        Ok(tracker.devices().cloned().collect())
    })
}

struct BtleplugEventQueue {
    events: VecDeque<CoordinatorEvent>,
    waker: Option<Waker>,
    closed: bool,
}

impl BtleplugEventQueue {
    fn push(&mut self, ev: CoordinatorEvent) {
        self.events.push_back(ev);
        if let Some(w) = self.waker.take() {
            w.wake();
        }
    }
}

struct PendingWrite {
    write_id: WriteId,
    token: BleWriteToken,
    mode: BleWriteMode,
    frame: Vec<u8>,
}

struct ActiveBtleplugLink {
    device_id: DeviceId,
    handle: ConnectionHandle,
    generation: ConnectionGeneration,
    peripheral: Peripheral,
    session: Mutex<BleAdapterSession>,
    write_tx: mpsc::UnboundedSender<PendingWrite>,
}

/// Desktop [`AsyncTransport`] backed by `btleplug`.
#[derive(Clone)]
pub struct BtleplugTransport {
    target_id: String,
    adapter_filter: Option<String>,
    lookup_timeout_ms: u64,
    max_payload: usize,
    clock: SystemAsyncClock,
    trace_origin_us: u64,
    attempt_origin_us: Arc<Mutex<u64>>,
    metrics: Arc<Mutex<TransportMetrics>>,
    rt: Arc<Runtime>,
    queue: Arc<Mutex<BtleplugEventQueue>>,
    link: Arc<Mutex<Option<Arc<ActiveBtleplugLink>>>>,
    cancelled_gen: Arc<Mutex<Option<ConnectionGeneration>>>,
    next_conn: Arc<Mutex<u64>>,
}

impl BtleplugTransport {
    pub fn new(
        target_id: impl Into<String>,
        adapter_filter: Option<String>,
        lookup_timeout_ms: u64,
        max_payload: usize,
        clock: SystemAsyncClock,
    ) -> Result<Self, String> {
        let rt = Runtime::new().map_err(|e| format!("tokio runtime: {e}"))?;
        let origin_us = clock.now_ms() * 1_000;
        Ok(Self {
            target_id: target_id.into(),
            adapter_filter,
            lookup_timeout_ms: lookup_timeout_ms.clamp(200, 300_000),
            max_payload: max_payload.clamp(20, 512),
            clock,
            trace_origin_us: origin_us,
            attempt_origin_us: Arc::new(Mutex::new(origin_us)),
            metrics: Arc::new(Mutex::new(TransportMetrics::default())),
            rt: Arc::new(rt),
            queue: Arc::new(Mutex::new(BtleplugEventQueue {
                events: VecDeque::new(),
                waker: None,
                closed: false,
            })),
            link: Arc::new(Mutex::new(None)),
            cancelled_gen: Arc::new(Mutex::new(None)),
            next_conn: Arc::new(Mutex::new(1)),
        })
    }

    pub fn reset_attempt_metrics(&self) {
        *lock_unpoisoned(&self.attempt_origin_us) = self.clock.now_ms() * 1_000;
        let mut m = lock_unpoisoned(&self.metrics);
        let trace = core::mem::take(&mut m.command_trace);
        *m = TransportMetrics {
            command_trace: trace,
            ..TransportMetrics::default()
        };
    }

    fn push_trace(
        metrics: &Arc<Mutex<TransportMetrics>>,
        clock: &SystemAsyncClock,
        trace_origin_us: u64,
        dir: &'static str,
        label: &'static str,
        bytes: usize,
    ) {
        let offset_us = (clock.now_ms() * 1_000).saturating_sub(trace_origin_us);
        lock_unpoisoned(metrics).record_command(CommandTimingEvent {
            offset_us,
            dir,
            label,
            bytes,
        });
    }

    pub fn metrics_snapshot(&self) -> TransportMetrics {
        lock_unpoisoned(&self.metrics).clone()
    }

    /// Synchronously disconnects the active BLE peripheral (bounded to 3s) so BlueZ
    /// releases the ACL link before a CLI process exits.
    pub fn disconnect_blocking(&self) {
        let taken = lock_unpoisoned(&self.link).take();
        if let Some(active) = taken {
            let _ = lock_unpoisoned(&active.session).retire("disconnected");
            let p = active.peripheral.clone();
            self.rt.block_on(async move {
                let _ = tokio::time::timeout(Duration::from_secs(3), p.disconnect()).await;
            });
        }
    }

    pub fn max_payload(&self) -> usize {
        self.max_payload
    }

    async fn find_adapter_and_peripheral(
        target: &str,
        timeout_ms: u64,
        adapter_filter: Option<&str>,
    ) -> Result<(Adapter, Peripheral), String> {
        let manager = Manager::new().await.map_err(|e| e.to_string())?;
        let adapter = select_adapter(&manager, adapter_filter).await?;
        let cached = adapter.peripherals().await.map_err(|e| e.to_string())?;
        if let Some(p) = find_unique_match(&cached, target).await? {
            return Ok((adapter, p));
        }

        let mut events = adapter
            .events()
            .await
            .map_err(|e| format!("btleplug adapter events: {e}"))?;
        adapter
            .start_scan(ScanFilter::default())
            .await
            .map_err(|e| e.to_string())?;

        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut found: Option<Peripheral> = None;

        while let Ok(Some(ev)) = tokio::time::timeout_at(
            deadline,
            std::future::poll_fn(|cx| events.as_mut().poll_next(cx)),
        )
        .await
        {
            let pid = match ev {
                CentralEvent::DeviceDiscovered(id)
                | CentralEvent::DeviceUpdated(id)
                | CentralEvent::ManufacturerDataAdvertisement { id, .. }
                | CentralEvent::ServicesAdvertisement { id, .. } => Some(id),
                _ => None,
            };
            if let Some(id) = pid {
                if let Ok(p) = adapter.peripheral(&id).await {
                    if peripheral_matches(&p, target).await {
                        found = Some(p);
                        break;
                    }
                }
            }
        }

        let _ = adapter.stop_scan().await;
        if let Some(p) = found {
            return Ok((adapter, p));
        }
        let after = adapter.peripherals().await.map_err(|e| e.to_string())?;
        if let Some(p) = find_unique_match(&after, target).await? {
            return Ok((adapter, p));
        }
        Err(format!(
            "BLE peripheral '{target}' not found within {timeout_ms}ms"
        ))
    }

    fn select_write_mode(props: BleCharacteristicProps, frame: &[u8]) -> BleWriteMode {
        let op = frame.get(1).copied().map(u32::from).unwrap_or(0);
        let is_bulk_data = matches!(op, wire::CMD_DIRECT_WRITE_DATA | wire::CMD_PIPE_WRITE_DATA);
        if is_bulk_data {
            if props.write_without_response {
                BleWriteMode::WithoutResponse
            } else {
                BleWriteMode::WithResponse
            }
        } else if props.write {
            BleWriteMode::WithResponse
        } else {
            BleWriteMode::WithoutResponse
        }
    }
    fn extract_characteristic_candidates(
        chars: std::collections::BTreeSet<Characteristic>,
    ) -> Vec<(Characteristic, BleCharacteristicCandidate)> {
        chars
            .into_iter()
            .filter_map(|c| {
                let su = uuid_to_16(c.service_uuid.as_bytes())?;
                let cu = uuid_to_16(c.uuid.as_bytes())?;
                let props = BleCharacteristicProps {
                    write: c.properties.contains(CharPropFlags::WRITE),
                    write_without_response: c
                        .properties
                        .contains(CharPropFlags::WRITE_WITHOUT_RESPONSE),
                    notify: c.properties.contains(CharPropFlags::NOTIFY),
                };
                Some((
                    c,
                    BleCharacteristicCandidate {
                        service_uuid_16: su,
                        char_uuid_16: cu,
                        props,
                    },
                ))
            })
            .collect()
    }

    async fn connect_and_subscribe_peripheral(
        target: &str,
        lookup_timeout_ms: u64,
        adapter_filter: Option<&str>,
        max_payload: usize,
        next_conn: &Arc<Mutex<u64>>,
    ) -> Result<(Peripheral, Characteristic, BleAdapterSession), String> {
        let (_adapter, p) =
            Self::find_adapter_and_peripheral(target, lookup_timeout_ms, adapter_filter).await?;
        let op_timeout = Duration::from_millis(lookup_timeout_ms);
        if !p.is_connected().await.unwrap_or(false) {
            tokio::time::timeout(op_timeout, p.connect())
                .await
                .map_err(|_| format!("ble connect timed out after {lookup_timeout_ms}ms"))?
                .map_err(|e| format!("ble connect: {e}"))?;
        }
        let mut candidates = Self::extract_characteristic_candidates(p.characteristics());
        let mut cand_refs: Vec<BleCharacteristicCandidate> =
            candidates.iter().map(|(_, c)| *c).collect();
        if discover_opendisplay_characteristic(&cand_refs).is_err() {
            tokio::time::timeout(op_timeout, p.discover_services())
                .await
                .map_err(|_| {
                    format!("ble discover_services timed out after {lookup_timeout_ms}ms")
                })?
                .map_err(|e| format!("ble discover_services: {e}"))?;
            candidates = Self::extract_characteristic_candidates(p.characteristics());
            cand_refs = candidates.iter().map(|(_, c)| *c).collect();
        }
        let disc = discover_opendisplay_characteristic(&cand_refs).map_err(|e| e.to_string())?;
        let target_char = candidates
            .into_iter()
            .find(|(_, c)| {
                c.service_uuid_16 == OPENDISPLAY_SERVICE_UUID_16
                    && c.char_uuid_16 == OPENDISPLAY_CHAR_UUID_16
            })
            .map(|(ch, _)| ch)
            .ok_or_else(|| "missing 0x2446 characteristic".to_string())?;

        let cid = {
            let mut nc = lock_unpoisoned(next_conn);
            let id = BleConnectionId(*nc);
            *nc += 1;
            id
        };
        let mut sess = BleAdapterSession::new(
            cid,
            disc,
            BleMtuLimits::from_att_mtu(Some(max_payload + 3), None, None),
            false,
            8,
        );
        sess.install_listener().map_err(|e| e.to_string())?;
        tokio::time::timeout(op_timeout, p.subscribe(&target_char))
            .await
            .map_err(|_| format!("ble subscribe timed out after {lookup_timeout_ms}ms"))?
            .map_err(|e| format!("ble subscribe: {e}"))?;
        sess.finish_subscribe(Ok(())).map_err(|e| e.to_string())?;
        Ok((p, target_char, sess))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_gatt_writer_task(
        rt_handle: &tokio::runtime::Handle,
        active: Arc<ActiveBtleplugLink>,
        ch: Characteristic,
        mut write_rx: mpsc::UnboundedReceiver<PendingWrite>,
        queue: Arc<Mutex<BtleplugEventQueue>>,
        metrics: Arc<Mutex<TransportMetrics>>,
        origin_us: Arc<Mutex<u64>>,
        clock: SystemAsyncClock,
    ) {
        let device_id = active.device_id;
        let handle = active.handle;
        let generation = active.generation;
        rt_handle.spawn(async move {
            while let Some(pw) = write_rx.recv().await {
                let write_type = match pw.mode {
                    BleWriteMode::WithResponse => WriteType::WithResponse,
                    BleWriteMode::WithoutResponse => WriteType::WithoutResponse,
                };
                let res = active.peripheral.write(&ch, &pw.frame, write_type).await;
                let rel_us =
                    (clock.now_ms() * 1_000).saturating_sub(*lock_unpoisoned(&origin_us));
                let cid = BleConnectionId(handle.0);
                match res {
                    Ok(()) => {
                        lock_unpoisoned(&metrics).last_local_complete_us = Some(rel_us);
                        let _ = lock_unpoisoned(&active.session).on_write_completed(cid, pw.token);
                        lock_unpoisoned(&queue).push(CoordinatorEvent::WriteCompleted {
                            device_id,
                            handle,
                            generation,
                            write_id: pw.write_id,
                        });
                    }
                    Err(e) => {
                        let _ = lock_unpoisoned(&active.session).on_write_failed(cid, pw.token);
                        lock_unpoisoned(&queue).push(CoordinatorEvent::WriteFailed {
                            device_id,
                            handle,
                            generation,
                            write_id: pw.write_id,
                            reason: e.to_string(),
                        });
                    }
                }
            }
        });
    }

    fn record_rx_notification_metrics(
        metrics: &Arc<Mutex<TransportMetrics>>,
        clock: &SystemAsyncClock,
        origin_us: &Arc<Mutex<u64>>,
        trace_origin_us: u64,
        value: &[u8],
    ) {
        let rel_us = (clock.now_ms() * 1_000).saturating_sub(*lock_unpoisoned(origin_us));
        Self::push_trace(
            metrics,
            clock,
            trace_origin_us,
            "rx",
            opcode_label("rx", value),
            value.len(),
        );
        if value.len() < 2 {
            return;
        }
        let resp = u32::from(value[0]);
        let op = u32::from(value[1]);
        if resp == wire::RESP_ACK
            && matches!(op, wire::CMD_DIRECT_WRITE_END | wire::CMD_PIPE_WRITE_END)
        {
            lock_unpoisoned(metrics).end_ack_us = Some(rel_us);
        } else if matches!(op, wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS) {
            lock_unpoisoned(metrics).refresh_us = Some(rel_us);
        }
    }

    fn retire_link_if_current(
        link_slot: &Arc<Mutex<Option<Arc<ActiveBtleplugLink>>>>,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        reason: &'static str,
    ) -> bool {
        let mut g = lock_unpoisoned(link_slot);
        let is_current = g
            .as_ref()
            .is_some_and(|l| l.handle == handle && l.generation == generation);
        if !is_current {
            return false;
        }
        let Some(active) = g.take() else {
            return false;
        };
        let _ = lock_unpoisoned(&active.session).retire(reason);
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_notification_reader_task(
        rt_handle: &tokio::runtime::Handle,
        peripheral: Peripheral,
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        queue: Arc<Mutex<BtleplugEventQueue>>,
        link_slot: Arc<Mutex<Option<Arc<ActiveBtleplugLink>>>>,
        metrics: Arc<Mutex<TransportMetrics>>,
        origin_us: Arc<Mutex<u64>>,
        trace_origin_us: u64,
        clock: SystemAsyncClock,
    ) {
        rt_handle.spawn(async move {
            if let Ok(mut stream) = peripheral.notifications().await {
                while let Some(n) =
                    std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
                {
                    if uuid_to_16(n.uuid.as_bytes()) != Some(OPENDISPLAY_CHAR_UUID_16) {
                        continue;
                    }
                    Self::record_rx_notification_metrics(
                        &metrics,
                        &clock,
                        &origin_us,
                        trace_origin_us,
                        &n.value,
                    );
                    let still_active = lock_unpoisoned(&link_slot)
                        .as_ref()
                        .is_some_and(|l| l.handle == handle && l.generation == generation);
                    if !still_active {
                        break;
                    }
                    lock_unpoisoned(&queue).push(CoordinatorEvent::Notification {
                        device_id,
                        handle,
                        generation,
                        frame: n.value,
                    });
                }
            }
            if Self::retire_link_if_current(
                &link_slot,
                handle,
                generation,
                "notification stream closed",
            ) {
                lock_unpoisoned(&queue).push(CoordinatorEvent::Disconnected {
                    device_id,
                    handle,
                    generation,
                });
            }
        });
    }

    fn dispatch_connect(
        &self,
        device_id: DeviceId,
        route_id: crate::coordinator::types::RouteId,
        generation: ConnectionGeneration,
    ) {
        let target = self.target_id.clone();
        let adapter_filter = self.adapter_filter.clone();
        let lookup_timeout_ms = self.lookup_timeout_ms;
        let max_payload = self.max_payload;
        let queue = Arc::clone(&self.queue);
        let link_slot = Arc::clone(&self.link);
        let cancelled_gen = Arc::clone(&self.cancelled_gen);
        let next_conn = Arc::clone(&self.next_conn);
        let metrics = Arc::clone(&self.metrics);
        let trace_origin_us = self.trace_origin_us;
        let origin_us = Arc::clone(&self.attempt_origin_us);
        let clock = self.clock.clone();
        let rt_handle = self.rt.handle().clone();

        Self::push_trace(&metrics, &clock, trace_origin_us, "sys", "connect_start", 0);
        self.rt.spawn(async move {
            let connect_res = Self::connect_and_subscribe_peripheral(
                &target,
                lookup_timeout_ms,
                adapter_filter.as_deref(),
                max_payload,
                &next_conn,
            )
            .await;
            let (p, ch, sess) = match connect_res {
                Ok(ok) => ok,
                Err(reason) => {
                    lock_unpoisoned(&queue).push(CoordinatorEvent::ConnectFailed {
                        device_id,
                        route_id,
                        generation,
                        kind: ConnectFailureKind::Transport,
                        reason,
                    });
                    return;
                }
            };
            if *lock_unpoisoned(&cancelled_gen) == Some(generation) {
                let _ = p.disconnect().await;
                return;
            }
            let handle = ConnectionHandle(sess.connection_id().0);
            let (write_tx, write_rx) = mpsc::unbounded_channel::<PendingWrite>();
            let active = Arc::new(ActiveBtleplugLink {
                device_id,
                handle,
                generation,
                peripheral: p.clone(),
                session: Mutex::new(sess),
                write_tx,
            });
            *lock_unpoisoned(&link_slot) = Some(Arc::clone(&active));

            Self::spawn_gatt_writer_task(
                &rt_handle,
                active,
                ch,
                write_rx,
                Arc::clone(&queue),
                Arc::clone(&metrics),
                Arc::clone(&origin_us),
                clock.clone(),
            );
            Self::spawn_notification_reader_task(
                &rt_handle,
                p,
                device_id,
                handle,
                generation,
                Arc::clone(&queue),
                link_slot,
                Arc::clone(&metrics),
                origin_us,
                trace_origin_us,
                clock.clone(),
            );
            Self::push_trace(&metrics, &clock, trace_origin_us, "sys", "connected", 0);
            lock_unpoisoned(&queue).push(CoordinatorEvent::Connected {
                device_id,
                route_id,
                handle,
                generation,
            });
        });
    }

    fn dispatch_disconnect(&self, device_id: DeviceId, generation: ConnectionGeneration) {
        *lock_unpoisoned(&self.cancelled_gen) = Some(generation);
        let taken = {
            let mut g = lock_unpoisoned(&self.link);
            if g.as_ref()
                .is_some_and(|l| l.device_id == device_id && l.generation == generation)
            {
                g.take()
            } else {
                None
            }
        };
        let Some(active) = taken else {
            return;
        };
        let _ = lock_unpoisoned(&active.session).retire("disconnected");
        let p = active.peripheral.clone();
        let queue = Arc::clone(&self.queue);
        let handle = active.handle;
        self.rt.spawn(async move {
            let _ = p.disconnect().await;
            lock_unpoisoned(&queue).push(CoordinatorEvent::Disconnected {
                device_id,
                handle,
                generation,
            });
        });
    }

    fn dispatch_retire_receive_path(
        &self,
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
    ) {
        let taken = {
            let mut g = lock_unpoisoned(&self.link);
            if g.as_ref().is_some_and(|l| {
                l.device_id == device_id && l.handle == handle && l.generation == generation
            }) {
                g.take()
            } else {
                None
            }
        };
        let Some(active) = taken else {
            return;
        };
        let _ = lock_unpoisoned(&active.session).retire("retired");
        let p = active.peripheral.clone();
        self.rt.spawn(async move {
            let _ = p.disconnect().await;
        });
    }

    fn record_tx_image_metrics(&self, frame: &[u8], now_ms: u64) {
        let rel_us =
            (now_ms * 1_000).saturating_sub(*lock_unpoisoned(&self.attempt_origin_us));
        Self::push_trace(
            &self.metrics,
            &self.clock,
            self.trace_origin_us,
            "tx",
            opcode_label("tx", frame),
            frame.len(),
        );
        let op = frame.get(1).copied().map(u32::from).unwrap_or(0);
        let is_image = matches!(
            op,
            wire::CMD_DIRECT_WRITE_START
                | wire::CMD_PARTIAL_WRITE_START
                | wire::CMD_DIRECT_WRITE_DATA
                | wire::CMD_DIRECT_WRITE_END
                | wire::CMD_PIPE_WRITE_START
                | wire::CMD_PIPE_WRITE_DATA
                | wire::CMD_PIPE_WRITE_END
        );
        if !is_image {
            return;
        }
        let mut m = lock_unpoisoned(&self.metrics);
        m.image_writes += 1;
        m.encoded_bytes += frame.len();
        if m.first_write_us.is_none() {
            m.first_write_us = Some(rel_us);
        }
        if matches!(op, wire::CMD_DIRECT_WRITE_DATA | wire::CMD_PIPE_WRITE_DATA) {
            m.last_data_submit_us = Some(rel_us);
        }
    }

    fn dispatch_transmit(
        &self,
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        write_id: WriteId,
        frame: Vec<u8>,
        now_ms: u64,
    ) {
        self.record_tx_image_metrics(&frame, now_ms);
        let active_opt = lock_unpoisoned(&self.link).clone();
        let Some(active) = active_opt.filter(|l| {
            l.device_id == device_id && l.handle == handle && l.generation == generation
        }) else {
            lock_unpoisoned(&self.queue).push(CoordinatorEvent::WriteFailed {
                device_id,
                handle,
                generation,
                write_id,
                reason: "BLE link not connected".to_string(),
            });
            return;
        };

        let begin_res = {
            let mut sess = lock_unpoisoned(&active.session);
            let mode = Self::select_write_mode(sess.props(), &frame);
            sess.begin_write(mode, &frame).map(|token| (mode, token))
        };
        let (mode, token) = match begin_res {
            Ok(pair) => pair,
            Err(e) => {
                lock_unpoisoned(&self.queue).push(CoordinatorEvent::WriteFailed {
                    device_id,
                    handle,
                    generation,
                    write_id,
                    reason: e.to_string(),
                });
                return;
            }
        };
        if active
            .write_tx
            .send(PendingWrite {
                write_id,
                token,
                mode,
                frame,
            })
            .is_err()
        {
            let _ = lock_unpoisoned(&active.session)
                .on_write_failed(BleConnectionId(handle.0), token);
            lock_unpoisoned(&self.queue).push(CoordinatorEvent::WriteFailed {
                device_id,
                handle,
                generation,
                write_id,
                reason: "BLE writer closed".to_string(),
            });
        }
    }
}

impl AsyncTransport for BtleplugTransport {
    async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, now_ms: u64) {
        for eff in effects {
            match eff {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    generation,
                    ..
                } => self.dispatch_connect(device_id, route_id, generation),
                CoordinatorEffect::Disconnect {
                    device_id,
                    generation,
                    ..
                }
                | CoordinatorEffect::CancelConnect {
                    device_id,
                    generation,
                    ..
                } => self.dispatch_disconnect(device_id, generation),
                CoordinatorEffect::RetireReceivePath {
                    device_id,
                    handle,
                    generation,
                } => self.dispatch_retire_receive_path(device_id, handle, generation),
                CoordinatorEffect::Transmit {
                    device_id,
                    handle,
                    generation,
                    write_id,
                    frame,
                    ..
                } => self.dispatch_transmit(device_id, handle, generation, write_id, frame, now_ms),
                _ => {}
            }
        }
    }

    async fn next_event(&mut self) -> Option<CoordinatorEvent> {
        std::future::poll_fn(|cx| {
            let mut q = lock_unpoisoned(&self.queue);
            if let Some(ev) = q.events.pop_front() {
                return Poll::Ready(Some(ev));
            }
            if q.closed {
                return Poll::Ready(None);
            }
            q.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}
