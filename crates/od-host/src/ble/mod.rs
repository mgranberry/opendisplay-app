//! OD-31: Portable shared BLE GATT contract, scripted traces, and optional `btleplug` backend.

#[cfg(all(feature = "ble-btleplug", not(target_arch = "wasm32")))]
pub mod btleplug_backend;
pub mod contract;
pub mod scripted_ble;

pub use contract::{
    discover_opendisplay_characteristic, normalize_ble_advertisement, BleAdapterSession,
    BleAdvertisementInput, BleCharacteristicCandidate, BleCharacteristicProps, BleConnectionId,
    BleContractError, BleDeviceKey, BleGattDiscoveryResult, BleManufacturerPayload, BleMtuLimits,
    BleNormalizedAdvertisement, BleScanTracker, BleSessionEvent, BleSessionPhase, BleWriteMode,
    BleWriteToken, ScanGeneration, BLE_ATT_OVERHEAD, BLE_CONSERVATIVE_FALLBACK_VALUE_LEN,
    BLE_MAX_REQUESTED_MTU, BLE_MAX_RX_QUEUE, OPENDISPLAY_CHAR_UUID_16, OPENDISPLAY_SERVICE_UUID_16,
};
pub use scripted_ble::{BleFaultScript, ScriptedBleTransport};
