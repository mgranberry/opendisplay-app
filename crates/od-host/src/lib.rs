//! Workspace crate; implementation will follow the architecture roadmap.
#![forbid(unsafe_code)]

pub mod auth;
pub mod ble;
pub mod coordinator;
pub mod lan;
pub mod mirror_core;
pub mod mirror_kernel;
pub mod png_preview;
pub mod raw_deflate;
pub mod report;
pub mod route_policy;
pub mod scripted;
pub mod sec2_client;
pub mod shadow;
pub mod target_lease;
pub mod update;
pub mod vault;
pub mod zlib;
