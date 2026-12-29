#![no_std]

//! Shared allocation-free device application core. Platform crates provide
//! controller bring-up, BLE event delivery, logging, interrupts and a display
//! configuration; this crate owns the application state for display uploads,
//! security, storage, OTA, and board power/telemetry.

#[cfg(feature = "zlib-rs")]
extern crate alloc;

pub mod board_config;
pub mod boot_screen;
pub mod command_dispatch;
pub mod config;
pub mod control;
pub mod display_types;
pub mod drive_admission;
#[cfg(feature = "epd")]
pub mod epd;
#[cfg(feature = "epd")]
pub mod flex_epd;
pub mod generated;
pub mod inflater_adapter;
pub mod lease;
pub mod ota;
pub mod power;
pub mod rtc_margin;
pub mod security;
#[cfg(feature = "ota-smp")]
pub mod smp_ota;
pub mod storage;
pub mod transfer_mux;
pub mod wake_hooks;

pub use display_types::{
    is_upload_start_frame, DeviceError, DeviceLogger, DevicePacket, DeviceProtocol, DeviceReply,
    DisplayConfiguration, DisplayProfile, DisplaySink, LoggingSink, PartialRect, PipeLimits,
    RefreshMode, UploadStartOutcome, MAX_DEVICE_PACKET_LEN, MAX_DEVICE_REPLY_LEN,
};
pub use drive_admission::{is_drive_temp_rejected, temp_c_from_half_c, UNKNOWN_TEMPERATURE_C};
pub use transfer_mux::{
    DeviceCore, RefreshOutcome, RefreshTicket, SharedCommittedEtag, SharedDevice, TransferMux,
    PIPE_BLE_LIMITS,
};
