//! OD-32: LAN discovery (DNS-SD / mDNS) and `u16` LE length-prefixed framed TCP transport.

pub mod discovery;
pub mod framing;
#[cfg(not(target_arch = "wasm32"))]
pub mod tcp;

pub use discovery::{
    build_mdns_ptr_query, classify_lan_target, format_mac_lower, parse_lan_service_record,
    parse_mac, resolve_mdns_selector, validate_lan_records, LanDiscoveryError, LanLinkClass,
    LanServiceRecord, LanTargetQuery, LanTargetResolveError, MdnsSelector,
    RejectedLanServiceRecord, ResolvedLanTarget, MDNS_OVERRIDE_ADDR_ENV, MDNS_SERVICE_FQDN,
};
#[cfg(not(target_arch = "wasm32"))]
pub use discovery::{
    discover_mdns_from_addr, discover_mdns_once, resolve_lan_target, resolve_lan_target_with_addr,
};
pub use framing::{
    encode_lan_frame, LanFrameDecoder, LanFrameError, LAN_HEADER_LEN, LAN_MAX_FRAME,
    LAN_MAX_PAYLOAD,
};
#[cfg(not(target_arch = "wasm32"))]
pub use tcp::{LoopbackLanServer, SystemAsyncClock, TcpTransport};
