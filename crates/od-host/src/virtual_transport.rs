//! Virtual tag transports: length-prefixed LAN TCP listener and single-active-client arbiter.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};

use od_proto::generated::wire_constants as wire;
use od_proto::virtual_tag::VirtualTagError;
use od_proto::virtual_tag_rx::{BaselineVirtualTag, RxReply};

pub const OPENDISPLAY_GATT_UUID_16: u16 = 0x2446;
pub const OPENDISPLAY_COMPANY_ID: u16 = 0x2446;
pub const OPENDISPLAY_MDNS_SERVICE: &str = "_opendisplay._tcp.local.";
pub const MAX_LAN_FRAME_BYTES: usize = wire::OD_LAN_MAX_FRAME as usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
    Ble,
    LanTcp,
}

#[derive(Debug)]
pub enum TransportError {
    Io(std::io::Error),
    VirtualTag(VirtualTagError),
    FrameTooLarge,
    SessionBusy,
}

impl From<std::io::Error> for TransportError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<VirtualTagError> for TransportError {
    fn from(err: VirtualTagError) -> Self {
        Self::VirtualTag(err)
    }
}

/// Enforces a single active client across BLE and LAN TCP transports with idle timeout.
#[derive(Debug, Default)]
pub struct SingleClientArbiter {
    active: Option<(TransportKind, u64)>,
    idle_elapsed_ms: u32,
}

impl SingleClientArbiter {
    pub const fn new() -> Self {
        Self {
            active: None,
            idle_elapsed_ms: 0,
        }
    }

    pub fn try_acquire(
        &mut self,
        kind: TransportKind,
        client_id: u64,
    ) -> Result<(), TransportError> {
        match self.active {
            None => {
                self.active = Some((kind, client_id));
                self.idle_elapsed_ms = 0;
                Ok(())
            }
            Some((k, id)) if k == kind && id == client_id => {
                self.idle_elapsed_ms = 0;
                Ok(())
            }
            Some(_) => Err(TransportError::SessionBusy),
        }
    }

    pub fn release(&mut self, kind: TransportKind, client_id: u64) {
        if self.active == Some((kind, client_id)) {
            self.active = None;
            self.idle_elapsed_ms = 0;
        }
    }

    /// Advances idle time; releases the active session if `idle_elapsed_ms > timeout_ms`.
    pub fn tick_idle(&mut self, delta_ms: u32, timeout_ms: u32) -> bool {
        if self.active.is_none() {
            return false;
        }
        self.idle_elapsed_ms = self.idle_elapsed_ms.saturating_add(delta_ms);
        if self.idle_elapsed_ms > timeout_ms {
            self.active = None;
            self.idle_elapsed_ms = 0;
            return true;
        }
        false
    }
}

/// Writes one length-prefixed OpenDisplay LAN TCP frame (`[len:2 BE][payload...]`).
pub fn write_lan_frame(stream: &mut TcpStream, payload: &[u8]) -> Result<(), TransportError> {
    if payload.len() > MAX_LAN_FRAME_BYTES {
        return Err(TransportError::FrameTooLarge);
    }
    let len = u16::try_from(payload.len()).map_err(|_| TransportError::FrameTooLarge)?;
    stream.write_all(&len.to_be_bytes())?;
    stream.write_all(payload)?;
    stream.flush()?;
    Ok(())
}

/// Reads one length-prefixed OpenDisplay LAN TCP frame (`[len:2 BE][payload...]`).
pub fn read_lan_frame(stream: &mut TcpStream) -> Result<Vec<u8>, TransportError> {
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr)?;
    let len = usize::from(u16::from_be_bytes(hdr));
    if len > MAX_LAN_FRAME_BYTES {
        return Err(TransportError::FrameTooLarge);
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    Ok(buf)
}

/// Serves one LAN TCP client against `BaselineVirtualTag` until EOF.
pub fn serve_lan_client(
    stream: &mut TcpStream,
    tag: &mut BaselineVirtualTag<'_>,
) -> Result<(), TransportError> {
    let mut out = [0u8; 256];
    let mut refresh = [0u8; 16];
    loop {
        let cmd = match read_lan_frame(stream) {
            Ok(c) => c,
            Err(TransportError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Ok(())
            }
            Err(e) => return Err(e),
        };
        match tag.handle_command(&cmd, &mut out, &mut refresh)? {
            RxReply::Single { len } => write_lan_frame(stream, &out[..len])?,
            RxReply::EndWithRefresh {
                end_len,
                refresh_len,
            } => {
                write_lan_frame(stream, &out[..end_len])?;
                write_lan_frame(stream, &refresh[..refresh_len])?;
            }
        }
    }
}

/// Binds a local LAN TCP listener on `addr` (e.g. `127.0.0.1:0` for ephemeral port).
pub fn bind_lan_listener(addr: SocketAddr) -> Result<TcpListener, TransportError> {
    Ok(TcpListener::bind(addr)?)
}
