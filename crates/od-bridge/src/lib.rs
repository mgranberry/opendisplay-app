//! Thin `flutter_rust_bridge` v2 FFI/WASM facade over `od-host` and `od-photo` (`OD-42`).
//!
//! Protocol state machines, dithering, and upload orchestration remain in Rust;
//! Flutter passes raw RGBA buffers and receives previews, progress events, and
//! terminal timing reports.

pub mod api;
pub mod ble;
pub mod cache;
pub(crate) mod cache_policy;
pub mod fleet;
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    dead_code,
    unused_imports,
    unused_variables
)]
mod frb_generated;
pub mod lan;
pub mod lease;
pub mod mirror_store;
pub mod odl_preview;
pub mod prefs;
pub(crate) mod prepare;
pub mod preview_store;
pub(crate) mod preview_surface;
pub mod progress;
pub(crate) mod studio_db;
