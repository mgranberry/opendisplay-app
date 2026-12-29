//! Pure-Rust, `#![no_std]`, `#![forbid(unsafe_code)]` BLE/IP OTA core.
//!
//! Provides FIPS 180-4 streaming SHA-256 verification, optional Unified Compressed
//! BLE OTA wire framing (`0x00A0`–`0x00A3`, feature `ota-rodie`), and optional
//! MCUmgr SMP v1/v2 bounded CBOR wire framing (feature `ota-smp`) shared by
//! embedded device receivers (`od-device` / `od-device-ble`) and host uploaders.

#![no_std]
#![forbid(unsafe_code)]

pub mod family;
pub mod sha256;
#[cfg(feature = "ota-smp")]
pub mod smp;
pub mod wire;
