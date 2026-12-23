//! OD-32: LAN discovery (DNS-SD / mDNS) and `u16` LE length-prefixed framed TCP transport.

pub mod discovery;
pub mod framing;
#[cfg(not(target_arch = "wasm32"))]
pub mod tcp;

#[cfg(not(target_arch = "wasm32"))]
pub use discovery::discover_mdns_once;
pub use discovery::{
    parse_lan_service_record, validate_lan_records, LanDiscoveryError, LanLinkClass,
    LanServiceRecord, MDNS_SERVICE_FQDN,
};
pub use framing::{
    encode_lan_frame, LanFrameDecoder, LanFrameError, LAN_HEADER_LEN, LAN_MAX_FRAME,
    LAN_MAX_PAYLOAD,
};
#[cfg(not(target_arch = "wasm32"))]
pub use tcp::{LoopbackLanServer, SystemAsyncClock, TcpTransport};
