//! `#![no_std]`, `#![forbid(unsafe_code)]` streaming [`OtaHasher`] SHA-256 contract
//! for OTA verification (`OD-184`, `OD-193`).
//!
//! Software (`sha2::Sha256`) and hardware (`EspHwSha256`, future `CRACEN`/`CRYPTOACC`)
//! implementations live in `od-crypto-rust` and platform crates so `od-ota` stays a pure,
//! zero-crypto-dependency wire framing crate.

pub use od_proto::crypto::{Sha256Hasher as OtaHasher, Sha256Hasher as Sha256Engine, SHA256_LEN};
