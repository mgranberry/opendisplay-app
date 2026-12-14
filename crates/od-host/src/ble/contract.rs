//! Portable shared BLE GATT contract for desktop (`btleplug`), Android (`universal_ble`),
//! embedded (`TrouBLE`), and Web Bluetooth.

use std::collections::{BTreeMap, VecDeque};

use od_proto::identity::{IdentityError, ManufacturerData, MANUFACTURER_ID};

use crate::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use crate::coordinator::types::{RouteCapabilities, RouteKind};

pub const OPENDISPLAY_SERVICE_UUID_16: u16 = 0x2446;
pub const OPENDISPLAY_CHAR_UUID_16: u16 = 0x2446;
pub const BLE_ATT_OVERHEAD: usize = 3;
pub const BLE_CONSERVATIVE_FALLBACK_VALUE_LEN: usize = 20;
pub const BLE_MAX_REQUESTED_MTU: usize = 512;
pub const BLE_MAX_RX_QUEUE: usize = 64;

/// Opaque platform-owned BLE peripheral identifier.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BleDeviceKey(pub String);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScanGeneration(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BleConnectionId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BleWriteToken(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BleWriteMode {
    WithResponse,
    WithoutResponse,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BleContractError {
    NotOpenDisplay,
    MalformedMsd(IdentityError),
    ConflictingMsd,
    MissingService,
    MissingCharacteristic,
    AmbiguousCharacteristic,
    MissingRequiredProperties,
    ListenerNotInstalled,
    SubscribeFailed(String),
    NotReady,
    EmptyFrame,
    FrameTooLarge { len: usize, max: usize },
    UnsupportedWriteMode(BleWriteMode),
    Backpressure { in_flight: usize, max: usize },
    ReceiveOverflow,
    StaleConnection,
    Retired,
    AdapterLost(String),
}

impl core::fmt::Display for BleContractError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for BleContractError {}

/// Effective characteristic value capacities for `WRITE` and `WRITE_NR`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BleMtuLimits {
    pub requested_mtu: usize,
    pub negotiated_att_mtu: Option<usize>,
    pub max_write_value: usize,
    pub max_write_nr_value: usize,
}

impl BleMtuLimits {
    /// Computes separate `WRITE` and `WRITE_NR` capacities from an ATT MTU and optional
    /// OS/tag per-mode caps. Deducts [`BLE_ATT_OVERHEAD`] once from an ATT MTU, or uses
    /// [`BLE_CONSERVATIVE_FALLBACK_VALUE_LEN`] when `att_mtu` is `None`.
    pub fn from_att_mtu(
        att_mtu: Option<usize>,
        max_write_override: Option<usize>,
        max_write_nr_override: Option<usize>,
    ) -> Self {
        let att_val = att_mtu
            .map(|mtu| {
                mtu.min(BLE_MAX_REQUESTED_MTU)
                    .saturating_sub(BLE_ATT_OVERHEAD)
                    .max(BLE_CONSERVATIVE_FALLBACK_VALUE_LEN)
            })
            .unwrap_or(BLE_CONSERVATIVE_FALLBACK_VALUE_LEN);
        let max_write_value = max_write_override.map_or(att_val, |o| att_val.min(o.max(1)));
        let max_write_nr_value = max_write_nr_override.map_or(att_val, |o| att_val.min(o.max(1)));
        Self {
            requested_mtu: BLE_MAX_REQUESTED_MTU,
            negotiated_att_mtu: att_mtu,
            max_write_value,
            max_write_nr_value,
        }
    }

    pub const fn effective_capacity(&self, mode: BleWriteMode) -> usize {
        match mode {
            BleWriteMode::WithResponse => self.max_write_value,
            BleWriteMode::WithoutResponse => self.max_write_nr_value,
        }
    }

    pub fn validate_frame(&self, mode: BleWriteMode, frame: &[u8]) -> Result<(), BleContractError> {
        if frame.is_empty() {
            return Err(BleContractError::EmptyFrame);
        }
        let max = self.effective_capacity(mode);
        if frame.len() > max {
            return Err(BleContractError::FrameTooLarge {
                len: frame.len(),
                max,
            });
        }
        Ok(())
    }
}

/// Raw manufacturer data from a platform BLE advertisement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BleManufacturerPayload<'a> {
    /// Platform provides company ID and payload separately (e.g. `btleplug`, `universal_ble`).
    Separated { company_id: u16, payload: &'a [u8] },
    /// Platform provides combined AD bytes including 2-byte LE company ID.
    CombinedRecord(&'a [u8]),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BleAdvertisementInput<'a> {
    pub device_key: BleDeviceKey,
    pub scan_generation: ScanGeneration,
    pub local_name: Option<String>,
    pub service_uuids_16: &'a [u16],
    pub manufacturer_data: &'a [BleManufacturerPayload<'a>],
    pub mac_hint: Option<[u8; 6]>,
    pub rssi: Option<i16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BleNormalizedAdvertisement {
    pub device_key: BleDeviceKey,
    pub scan_generation: ScanGeneration,
    pub local_name: Option<String>,
    pub mac_hint: Option<[u8; 6]>,
    pub rssi: Option<i16>,
    pub msd: Option<ManufacturerData>,
    pub msd_error: Option<IdentityError>,
    pub raw_msd: Option<(u16, Vec<u8>)>,
}

impl BleNormalizedAdvertisement {
    pub fn to_discovery_observation(&self, limits: BleMtuLimits) -> DiscoveryObservation<'_> {
        let payload = match &self.raw_msd {
            Some((company_id, bytes)) => DiscoveryPayload::BleMsd {
                company_id: *company_id,
                payload: bytes.as_slice(),
            },
            None => DiscoveryPayload::None,
        };
        DiscoveryObservation {
            route_kind: RouteKind::Ble {
                peripheral_id: self.device_key.0.clone(),
                address: self.mac_hint,
            },
            route_caps: RouteCapabilities {
                max_payload: limits.max_write_value.max(limits.max_write_nr_value),
                supports_encryption: true,
                supports_ordered_drain: false,
                ..RouteCapabilities::default()
            },
            display_name: self.local_name.clone(),
            hardware_key: self.mac_hint.map(HardwareKey::MacAddress),
            target_hint: None,
            panel_hint: None,
            payload,
        }
    }
}

/// Normalizes one BLE advertisement through `od_proto::identity::ManufacturerData`.
///
/// Accepts advertisements without a service UUID when company ID `0x2446` MSD is present,
/// and surfaces malformed or conflicting MSD rather than silently dropping the observation.
pub fn normalize_ble_advertisement(
    input: &BleAdvertisementInput<'_>,
) -> Result<BleNormalizedAdvertisement, BleContractError> {
    let has_service = input
        .service_uuids_16
        .contains(&OPENDISPLAY_SERVICE_UUID_16);
    let mut decoded_msd: Option<ManufacturerData> = None;
    let mut msd_error: Option<IdentityError> = None;
    let mut raw_msd: Option<(u16, Vec<u8>)> = None;

    for item in input.manufacturer_data {
        let (company_id, payload, res) = match item {
            BleManufacturerPayload::Separated {
                company_id,
                payload,
            } => (
                *company_id,
                *payload,
                ManufacturerData::decode(*company_id, payload),
            ),
            BleManufacturerPayload::CombinedRecord(rec) => {
                if rec.len() < 2 {
                    if has_service && msd_error.is_none() {
                        msd_error = Some(IdentityError::Truncated);
                    }
                    continue;
                }
                let cid = u16::from_le_bytes([rec[0], rec[1]]);
                (cid, &rec[2..], ManufacturerData::decode_record(rec))
            }
        };

        if company_id != MANUFACTURER_ID {
            continue;
        }
        match res {
            Ok(parsed) => {
                if let Some(prev) = decoded_msd {
                    if prev != parsed {
                        return Err(BleContractError::ConflictingMsd);
                    }
                }
                decoded_msd = Some(parsed);
                raw_msd = Some((company_id, payload.to_vec()));
            }
            Err(e) => {
                msd_error = Some(e);
                raw_msd = Some((company_id, payload.to_vec()));
            }
        }
    }

    if !has_service && decoded_msd.is_none() && msd_error.is_none() {
        return Err(BleContractError::NotOpenDisplay);
    }

    Ok(BleNormalizedAdvertisement {
        device_key: input.device_key.clone(),
        scan_generation: input.scan_generation,
        local_name: input.local_name.clone(),
        mac_hint: input.mac_hint,
        rssi: input.rssi,
        msd: decoded_msd,
        msd_error,
        raw_msd,
    })
}

/// Deduplicates BLE scan observations by opaque [`BleDeviceKey`] without merging by name.
#[derive(Default)]
pub struct BleScanTracker {
    generation: u64,
    seen: BTreeMap<BleDeviceKey, BleNormalizedAdvertisement>,
}

impl BleScanTracker {
    pub fn start_scan(&mut self) -> ScanGeneration {
        self.generation += 1;
        self.seen.clear();
        ScanGeneration(self.generation)
    }

    pub fn current_generation(&self) -> ScanGeneration {
        ScanGeneration(self.generation)
    }

    /// Ingests an advertisement for `expected_gen`; stale generations are ignored (`Ok(false)`).
    pub fn ingest(&mut self, input: &BleAdvertisementInput<'_>) -> Result<bool, BleContractError> {
        if input.scan_generation.0 != self.generation {
            return Ok(false);
        }
        let norm = normalize_ble_advertisement(input)?;
        self.seen.insert(norm.device_key.clone(), norm);
        Ok(true)
    }

    pub fn devices(&self) -> impl Iterator<Item = &BleNormalizedAdvertisement> {
        self.seen.values()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BleCharacteristicProps {
    pub write: bool,
    pub write_without_response: bool,
    pub notify: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BleCharacteristicCandidate {
    pub service_uuid_16: u16,
    pub char_uuid_16: u16,
    pub props: BleCharacteristicProps,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BleGattDiscoveryResult {
    pub props: BleCharacteristicProps,
}

/// Validates discovered GATT characteristics for service `0x2446` / char `0x2446`.
pub fn discover_opendisplay_characteristic(
    candidates: &[BleCharacteristicCandidate],
) -> Result<BleGattDiscoveryResult, BleContractError> {
    let matching: Vec<&BleCharacteristicCandidate> = candidates
        .iter()
        .filter(|c| {
            c.service_uuid_16 == OPENDISPLAY_SERVICE_UUID_16
                && c.char_uuid_16 == OPENDISPLAY_CHAR_UUID_16
        })
        .collect();
    if matching.is_empty() {
        return Err(BleContractError::MissingCharacteristic);
    }
    if matching.len() > 1 {
        return Err(BleContractError::AmbiguousCharacteristic);
    }
    let props = matching[0].props;
    if !props.notify || (!props.write && !props.write_without_response) {
        return Err(BleContractError::MissingRequiredProperties);
    }
    Ok(BleGattDiscoveryResult { props })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BleSessionPhase {
    Discovered,
    ListenerInstalled,
    Ready,
    Retired,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BleSessionEvent {
    WriteCompleted {
        connection_id: BleConnectionId,
        token: BleWriteToken,
        mode: BleWriteMode,
    },
    Notification {
        connection_id: BleConnectionId,
        frame: Vec<u8>,
    },
    Disconnected {
        connection_id: BleConnectionId,
        reason: String,
    },
}

/// Portable per-connection BLE GATT contract state machine.
///
/// Enforces listener-before-subscribe readiness, bounded outstanding writes,
/// `WRITE_NR` vs `WRITE` completion semantics, receive overflow checks, and
/// callback provenance/generation isolation.
pub struct BleAdapterSession {
    connection_id: BleConnectionId,
    phase: BleSessionPhase,
    props: BleCharacteristicProps,
    limits: BleMtuLimits,
    supports_ordered_drain: bool,
    max_in_flight: usize,
    next_token: u64,
    in_flight: VecDeque<(BleWriteToken, BleWriteMode)>,
    rx_queue: VecDeque<BleSessionEvent>,
}

impl BleAdapterSession {
    pub fn new(
        connection_id: BleConnectionId,
        discovery: BleGattDiscoveryResult,
        limits: BleMtuLimits,
        supports_ordered_drain: bool,
        max_in_flight: usize,
    ) -> Self {
        Self {
            connection_id,
            phase: BleSessionPhase::Discovered,
            props: discovery.props,
            limits,
            supports_ordered_drain,
            max_in_flight: max_in_flight.max(1),
            next_token: 1,
            in_flight: VecDeque::new(),
            rx_queue: VecDeque::new(),
        }
    }

    pub const fn connection_id(&self) -> BleConnectionId {
        self.connection_id
    }

    pub const fn phase(&self) -> BleSessionPhase {
        self.phase
    }

    pub const fn limits(&self) -> BleMtuLimits {
        self.limits
    }

    pub const fn supports_ordered_drain(&self) -> bool {
        self.supports_ordered_drain
    }

    pub const fn props(&self) -> BleCharacteristicProps {
        self.props
    }

    pub fn recompute_mtu(
        &mut self,
        att_mtu: Option<usize>,
        max_write_override: Option<usize>,
        max_write_nr_override: Option<usize>,
    ) {
        self.limits =
            BleMtuLimits::from_att_mtu(att_mtu, max_write_override, max_write_nr_override);
    }

    pub fn install_listener(&mut self) -> Result<(), BleContractError> {
        if self.phase == BleSessionPhase::Retired {
            return Err(BleContractError::Retired);
        }
        self.phase = BleSessionPhase::ListenerInstalled;
        Ok(())
    }

    /// Signals readiness only after listener installation and subscription succeed.
    pub fn finish_subscribe(
        &mut self,
        subscribe_ok: Result<(), String>,
    ) -> Result<(), BleContractError> {
        if self.phase == BleSessionPhase::Retired {
            return Err(BleContractError::Retired);
        }
        if self.phase != BleSessionPhase::ListenerInstalled {
            return Err(BleContractError::ListenerNotInstalled);
        }
        match subscribe_ok {
            Ok(()) => {
                self.phase = BleSessionPhase::Ready;
                Ok(())
            }
            Err(reason) => {
                self.phase = BleSessionPhase::Retired;
                Err(BleContractError::SubscribeFailed(reason))
            }
        }
    }

    /// Validates mode support, frame size, and backpressure before queuing a write.
    pub fn begin_write(
        &mut self,
        mode: BleWriteMode,
        frame: &[u8],
    ) -> Result<BleWriteToken, BleContractError> {
        if self.phase == BleSessionPhase::Retired {
            return Err(BleContractError::Retired);
        }
        if self.phase != BleSessionPhase::Ready {
            return Err(BleContractError::NotReady);
        }
        let supported = match mode {
            BleWriteMode::WithResponse => self.props.write,
            BleWriteMode::WithoutResponse => self.props.write_without_response,
        };
        if !supported {
            return Err(BleContractError::UnsupportedWriteMode(mode));
        }
        self.limits.validate_frame(mode, frame)?;
        if self.in_flight.len() >= self.max_in_flight {
            return Err(BleContractError::Backpressure {
                in_flight: self.in_flight.len(),
                max: self.max_in_flight,
            });
        }
        let token = BleWriteToken(self.next_token);
        self.next_token += 1;
        self.in_flight.push_back((token, mode));
        Ok(token)
    }

    /// Records local GATT write completion. Never invents a remote ACK notification for `WRITE_NR`.
    pub fn on_write_completed(
        &mut self,
        connection_id: BleConnectionId,
        token: BleWriteToken,
    ) -> Result<bool, BleContractError> {
        if connection_id != self.connection_id || self.phase == BleSessionPhase::Retired {
            return Ok(false);
        }
        let Some(pos) = self.in_flight.iter().position(|(t, _)| *t == token) else {
            return Ok(false);
        };
        let (_, mode) = self.in_flight.remove(pos).expect("valid pos");
        self.push_rx(BleSessionEvent::WriteCompleted {
            connection_id,
            token,
            mode,
        })?;
        Ok(true)
    }

    /// Releases an in-flight write slot when a GATT write fails locally.
    pub fn on_write_failed(
        &mut self,
        connection_id: BleConnectionId,
        token: BleWriteToken,
    ) -> bool {
        if connection_id != self.connection_id || self.phase == BleSessionPhase::Retired {
            return false;
        }
        let Some(pos) = self.in_flight.iter().position(|(t, _)| *t == token) else {
            return false;
        };
        let _ = self.in_flight.remove(pos);
        true
    }

    /// Records an incoming GATT notification (accepted even before local write completion).
    pub fn on_notification(
        &mut self,
        connection_id: BleConnectionId,
        frame: Vec<u8>,
    ) -> Result<bool, BleContractError> {
        if connection_id != self.connection_id || self.phase == BleSessionPhase::Retired {
            return Ok(false);
        }
        self.push_rx(BleSessionEvent::Notification {
            connection_id,
            frame,
        })?;
        Ok(true)
    }

    /// Retires the session on cancellation or disconnect, clearing queued events and in-flight writes.
    pub fn retire(&mut self, reason: impl Into<String>) -> BleSessionEvent {
        self.phase = BleSessionPhase::Retired;
        self.in_flight.clear();
        self.rx_queue.clear();
        BleSessionEvent::Disconnected {
            connection_id: self.connection_id,
            reason: reason.into(),
        }
    }

    pub fn pop_event(&mut self) -> Option<BleSessionEvent> {
        self.rx_queue.pop_front()
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    fn push_rx(&mut self, ev: BleSessionEvent) -> Result<(), BleContractError> {
        if self.rx_queue.len() >= BLE_MAX_RX_QUEUE {
            return Err(BleContractError::ReceiveOverflow);
        }
        self.rx_queue.push_back(ev);
        Ok(())
    }
}
