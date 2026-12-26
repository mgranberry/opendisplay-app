//! Workspace crate; implementation will follow the architecture roadmap.
#![no_std]
#![forbid(unsafe_code)]

pub mod battery;
pub mod battery_cal;
pub mod budget;
pub mod command;
pub mod compress;
pub mod config;
pub mod config_read;
pub mod crypto;
pub mod direct;
pub mod direct_receiver;
pub mod drive_modes;
pub mod generated;
pub mod identity;
pub mod image_upload;
pub mod inflate;
pub mod lifecycle;
pub mod obligations;
pub mod pipe;
pub mod pipe_receiver;
pub mod pipe_sender;
pub mod response;
pub mod sack;
pub mod upload_policy;
pub mod wire;

#[cfg(kani)]
mod proofs;

pub mod session;
pub use session::Session;
