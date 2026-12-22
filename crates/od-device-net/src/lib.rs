//! Allocation-free `no_std` IP transport layer for OpenDisplay embedded boards
//! (`OD-137` Thread `TCPlp`/UDPv6 and Wi-Fi `embassy-net` TCP).
//!
//! Shares one length-prefixed TCP framing, session runner, UDP single-peer
//! ownership lock, SED/Wi-Fi adaptive radio cadence, DNS-SD/SRP TXT builder,
//! and Flex TLV Thread dataset codec across nRF52840, ESP32-C6, ESP32-C3, and
//! host loopback tests.

#![no_std]
#![forbid(unsafe_code)]

pub mod cadence;
pub mod discovery;
pub mod discovery_state;
pub mod framing;
pub mod mdns;
pub mod session;
pub mod telemetry_push;
pub mod thread_config;
pub mod wifi_config;
pub mod wifi_power;
