//! `#![no_std]`, zero-heap embedded BLE central sender for OpenDisplay tags (`OD-105`).
//!
//! Gated behind the `central` Cargo feature so peripheral-only firmware builds
//! pay zero flash or RAM overhead.
//!
//! Layers:
//! - [`discovery`]: zero-alloc BLE advertisement parser for `0x2446` service UUID,
//!   local name, and OpenDisplay Manufacturer Specific Data (`od_proto::identity::ManufacturerData`).
//! - [`link`]: narrow async [`CentralLink`] transport seam + [`CentralTimeouts`].
//! - [`session`]: [`CentralSession`] driving `od_proto::config_read::ConfigReader` and
//!   `od_proto::image_upload::ImageUpload` with bounded TX/RX buffers, write-credit gating,
//!   timeout handling, and disconnect cleanup.
//! - [`trouble_adapter`]: `trouble-host 0.8.0` [`TroubleCentralLink`] implementing
//!   `0x2446` GATT service/characteristic discovery, CCCD subscription, and ATT MTU negotiation.

pub mod discovery;
pub mod link;
pub mod session;
pub mod trouble_adapter;

pub use discovery::{parse_opendisplay_advertisement, DiscoveredTag, MAX_TAG_NAME_LEN};
pub use link::{CentralLink, CentralTimeouts, TryNotification};
pub use session::{CentralError, CentralSession, CentralUploadError};
pub use trouble_adapter::{
    CentralPacket, CentralPacketPool, TroubleCentralError, TroubleCentralLink,
    CENTRAL_PACKET_POOL_MTU, MIN_CENTRAL_PACKET_POOL_SIZE,
};
