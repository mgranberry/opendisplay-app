//! Discovery ingestion, stable device identity, and cross-transport alias resolution.
//!
//! Alias rules:
//! - A verified [`HardwareKey`] (canonical MAC, serial, or `READ_IDENT` fingerprint)
//!   establishes cross-transport aliases (e.g. BLE + LAN) under one [`DeviceId`].
//! - Display names **never** merge two devices: two tags with the same display name
//!   always receive distinct [`DeviceId`]s.
//! - Conflicting discovery records (e.g. same `HardwareKey` with incompatible
//!   [`FirmwareTarget`] or panel geometry) are kept provisional and recorded in
//!   `provisional_conflicts`, blocking mutations until reconciled.
//! - Reconciling an alias moves routes under the existing [`DeviceId`] without
//!   creating a second owner/queue or transferring any authorization slot.

use std::collections::HashMap;

use od_proto::identity::{DeviceIdentity, FirmwareTarget, IdentityError, ManufacturerData};

use super::types::{DeviceId, RouteCapabilities, RouteId, RouteKind};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum HardwareKey {
    MacAddress([u8; 6]),
    Serial(String),
    IdentFingerprint(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiscoveryPayload<'a> {
    BleMsd { company_id: u16, payload: &'a [u8] },
    LanHexMsd { hex: &'a [u8] },
    ReadMsd { frame: &'a [u8] },
    ReadIdent { frame: &'a [u8] },
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryObservation<'a> {
    pub route_kind: RouteKind,
    pub route_caps: RouteCapabilities,
    pub display_name: Option<String>,
    pub hardware_key: Option<HardwareKey>,
    pub target_hint: Option<FirmwareTarget>,
    pub panel_hint: Option<(u16, u16)>,
    pub payload: DiscoveryPayload<'a>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedObservation {
    pub msd: Option<ManufacturerData>,
    pub target: Option<FirmwareTarget>,
    pub panel: Option<(u16, u16)>,
}

pub fn parse_discovery_payload(
    payload: DiscoveryPayload<'_>,
) -> Result<ParsedObservation, IdentityError> {
    match payload {
        DiscoveryPayload::BleMsd {
            company_id,
            payload,
        } => {
            let msd = ManufacturerData::decode(company_id, payload)?;
            Ok(ParsedObservation {
                msd: Some(msd),
                target: None,
                panel: None,
            })
        }
        DiscoveryPayload::LanHexMsd { hex } => {
            let msd = ManufacturerData::decode_lan_hex(hex)?;
            Ok(ParsedObservation {
                msd: Some(msd),
                target: None,
                panel: None,
            })
        }
        DiscoveryPayload::ReadMsd { frame } => {
            let msd = ManufacturerData::decode_read_msd(frame)?;
            Ok(ParsedObservation {
                msd: Some(msd),
                target: None,
                panel: None,
            })
        }
        DiscoveryPayload::ReadIdent { frame } => {
            let ident = DeviceIdentity::decode(frame)?;
            Ok(ParsedObservation {
                msd: None,
                target: Some(ident.target),
                panel: primary_panel(&ident),
            })
        }
        DiscoveryPayload::None => Ok(ParsedObservation {
            msd: None,
            target: None,
            panel: None,
        }),
    }
}

pub(super) fn primary_panel(ident: &DeviceIdentity) -> Option<(u16, u16)> {
    ident
        .displays()
        .first()
        .map(|d| (d.pixel_width, d.pixel_height))
}

#[derive(Clone, Debug)]
pub struct IdentityRegistry {
    next_device_id: u64,
    next_route_id: u64,
    hardware_to_device: HashMap<HardwareKey, DeviceId>,
    device_to_hardware: HashMap<DeviceId, HardwareKey>,
    route_key_to_device: HashMap<RouteKind, DeviceId>,
}

impl Default for IdentityRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl IdentityRegistry {
    pub fn new() -> Self {
        Self {
            next_device_id: 1,
            next_route_id: 1,
            hardware_to_device: HashMap::new(),
            device_to_hardware: HashMap::new(),
            route_key_to_device: HashMap::new(),
        }
    }

    pub fn with_initial_ids(mut self, next_device_id: u64, next_route_id: u64) -> Self {
        self.next_device_id = next_device_id;
        self.next_route_id = next_route_id;
        self
    }

    pub fn alloc_device_id(&mut self) -> Option<DeviceId> {
        let id = DeviceId(self.next_device_id);
        let next = self.next_device_id.checked_add(1)?;
        self.next_device_id = next;
        Some(id)
    }

    pub(super) fn has_route_id_capacity(&self) -> bool {
        self.next_route_id.checked_add(1).is_some()
    }

    pub fn alloc_route_id(&mut self) -> Option<RouteId> {
        let id = RouteId(self.next_route_id);
        let next = self.next_route_id.checked_add(1)?;
        self.next_route_id = next;
        Some(id)
    }

    pub fn lookup_by_hardware(&self, key: &HardwareKey) -> Option<DeviceId> {
        self.hardware_to_device.get(key).copied()
    }

    pub fn lookup_by_route(&self, kind: &RouteKind) -> Option<DeviceId> {
        self.route_key_to_device.get(kind).copied()
    }

    pub fn bind_hardware(&mut self, key: HardwareKey, device_id: DeviceId) {
        if let Some(prev_dev) = self.hardware_to_device.insert(key.clone(), device_id) {
            if prev_dev != device_id {
                self.device_to_hardware.remove(&prev_dev);
            }
        }
        if let Some(prev_key) = self.device_to_hardware.insert(device_id, key.clone()) {
            if prev_key != key {
                self.hardware_to_device.remove(&prev_key);
            }
        }
    }

    pub fn bind_route(&mut self, kind: RouteKind, device_id: DeviceId) {
        self.route_key_to_device.insert(kind, device_id);
    }

    pub fn unbind_route(&mut self, kind: &RouteKind) {
        self.route_key_to_device.remove(kind);
    }

    pub fn hardware_for_device(&self, device_id: DeviceId) -> Option<&HardwareKey> {
        self.device_to_hardware.get(&device_id)
    }

    /// Remove all hardware and route bindings pointing to `device_id`.
    pub fn unbind_device(&mut self, device_id: DeviceId) {
        if let Some(hw) = self.device_to_hardware.remove(&device_id) {
            if self.hardware_to_device.get(&hw) == Some(&device_id) {
                self.hardware_to_device.remove(&hw);
            }
        }
        self.route_key_to_device.retain(|_, dev| *dev != device_id);
    }

    pub(super) fn iter_hardware(&self) -> impl Iterator<Item = (&HardwareKey, DeviceId)> {
        self.hardware_to_device.iter().map(|(k, &v)| (k, v))
    }

    pub(super) fn iter_device_hardware(&self) -> impl Iterator<Item = (DeviceId, &HardwareKey)> {
        self.device_to_hardware.iter().map(|(&k, v)| (k, v))
    }

    pub(super) fn iter_routes(&self) -> impl Iterator<Item = (&RouteKind, DeviceId)> {
        self.route_key_to_device.iter().map(|(k, &v)| (k, v))
    }
}
