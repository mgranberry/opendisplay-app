//! Pure-Rust, `#![no_std]`, `#![forbid(unsafe_code)]` Unified Compressed BLE OTA core.
//!
//! Provides FIPS 180-4 streaming SHA-256 verification and wire framing (`0x00A0`–`0x00A3`)
//! shared by both embedded device receivers (`od-device` / `od-device-ble`) and host
//! uploaders (`od-host`).

#![no_std]
#![forbid(unsafe_code)]

pub mod sha256;
pub mod wire;
