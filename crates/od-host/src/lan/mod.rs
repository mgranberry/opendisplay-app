//! OD-32: LAN discovery (DNS-SD / mDNS) and `u16` LE length-prefixed framed TCP transport.

pub mod discovery;
pub mod framing;
#[cfg(not(target_arch = "wasm32"))]
pub mod tcp;
#[cfg(not(target_arch = "wasm32"))]
pub mod udp;

#[cfg(not(target_arch = "wasm32"))]
pub use discovery::{discover_mdns_once, discover_mdns_udp_once};
pub use discovery::{
    parse_lan_service_record, validate_lan_records, LanDiscoveryError, LanLinkClass,
    LanServiceRecord, MDNS_SERVICE_FQDN, MDNS_UDP_SERVICE_FQDN, OD_LAN_UDP_SERVICE,
};
pub use framing::{
    encode_lan_frame, LanFrameDecoder, LanFrameError, LAN_HEADER_LEN, LAN_MAX_FRAME,
    LAN_MAX_PAYLOAD,
};
#[cfg(not(target_arch = "wasm32"))]
pub use tcp::{LoopbackLanServer, SystemAsyncClock, TcpTransport};
#[cfg(not(target_arch = "wasm32"))]
pub use udp::{
    ReceivedTelemetryEvent, UdpTelemetryReceiver, UdpTransport, CMD_TELEMETRY_PUSH,
    TELEMETRY_PUSH_ACK_LEN, TELEMETRY_PUSH_FRAME_LEN, TELEMETRY_PUSH_VERSION,
    TELEMETRY_SUBSCRIBE_LEN, UDP_THREAD_MAX_PAYLOAD, UDP_THREAD_PACE_DELAY,
};
