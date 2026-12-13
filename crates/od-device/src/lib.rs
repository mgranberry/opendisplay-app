#![no_std]

//! Shared allocation-free device application core. Platform crates provide
//! controller bring-up, BLE event delivery, logging, interrupts and a display
//! configuration; this crate owns the application state for a Direct upload.

use od_proto::generated::wire_constants as wire;

/// Current client command frames carry a zero-valued leading envelope byte.
/// This is the command envelope prefix, not the protocol major version.
const CURRENT_COMMAND_ENVELOPE_PREFIX: u8 = 0;

/// Device-specific display configuration injected by the board application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayConfiguration {
    pub width: u16,
    pub height: u16,
    /// DisplayConfig color scheme wire value.
    pub color_scheme: u8,
}

impl DisplayConfiguration {
    fn mono_frame_len(self) -> Option<usize> {
        if self.width == 0 || self.height == 0 || self.color_scheme != wire::ColorScheme::Mono as u8
        {
            return None;
        }
        usize::from(self.width.div_ceil(8)).checked_mul(usize::from(self.height))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceError {
    UnsupportedDisplay,
    FrameTooLarge,
    PacketTooLarge,
    InvalidRequest,
    ConnectionCapacity,
    GenerationExhausted,
    RetiredConnection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceReply {
    pub response: [u8; 2],
    pub image_complete: bool,
    /// Offset of accepted DATA within the packed frame.
    pub data_offset: Option<usize>,
}

/// Receives accepted packed DATA in wire order, in bounded transport chunks.
/// Chunk boundaries can cross scanlines, controller parts, or plane boundaries.
/// The demo logs bytes. A hardware sink needs fallible, backpressured begin,
/// write, commit and abort operations with panel-specific addressing.
pub trait DeviceLogger: Clone {
    fn image_chunk(&mut self, offset: usize, packed: &[u8], display: DisplayConfiguration);
    fn image_complete(&mut self, display: DisplayConfiguration);
}

/// Maximum owned packet scratch allowed by the BLE frame format.
pub const MAX_DEVICE_PACKET_LEN: usize = wire::OD_BLE_MAX_FRAME as usize;

/// An owned bounded request packet. Passing this by value into a client future
/// detaches it from the transport event buffer; dropping that future releases
/// the packet storage with the rest of the client task.
pub struct DevicePacket {
    bytes: [u8; MAX_DEVICE_PACKET_LEN],
    len: usize,
}

impl DevicePacket {
    pub fn copy_from(packet: &[u8]) -> Result<Self, DeviceError> {
        if packet.len() > MAX_DEVICE_PACKET_LEN {
            return Err(DeviceError::PacketTooLarge);
        }
        let mut owned = Self {
            bytes: [0; MAX_DEVICE_PACKET_LEN],
            len: packet.len(),
        };
        owned.bytes[..packet.len()].copy_from_slice(packet);
        Ok(owned)
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// Async handoff from a transport event to one client's protocol state.
/// Implementations and their future are statically dispatched, allocation-free,
/// and may yield while performing protocol work. The future is local-executor
/// friendly and intentionally does not require `Send`.
#[allow(async_fn_in_trait)]
pub trait DeviceProtocol {
    type Error;

    async fn process_packet(&mut self, packet: DevicePacket) -> Result<DeviceReply, Self::Error>;
}

impl<const CAPACITY: usize> DeviceProtocol for DeviceCore<CAPACITY> {
    type Error = DeviceError;

    async fn process_packet(&mut self, packet: DevicePacket) -> Result<DeviceReply, Self::Error> {
        self.on_request(packet.as_slice())
    }
}

/// Direct image receiver state shared by all platform applications.
pub struct DeviceCore<const CAPACITY: usize> {
    expected: usize,
    received: usize,
    writing: bool,
}

impl<const CAPACITY: usize> DeviceCore<CAPACITY> {
    pub fn new(display: DisplayConfiguration) -> Result<Self, DeviceError> {
        let expected = display
            .mono_frame_len()
            .ok_or(DeviceError::UnsupportedDisplay)?;
        if expected > CAPACITY {
            return Err(DeviceError::FrameTooLarge);
        }
        Ok(Self {
            expected,
            received: 0,
            writing: false,
        })
    }

    /// Consume one unencrypted v2 request payload and return its simulated
    /// command response. The transport adapter owns notification delivery.
    pub fn on_request(&mut self, request: &[u8]) -> Result<DeviceReply, DeviceError> {
        let (&version, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&command, payload) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if version != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }
        let mut status = wire::RESP_NACK as u8;
        let mut image_complete = false;
        let mut data_offset = None;
        match u32::from(command) {
            wire::CMD_DIRECT_WRITE_START if payload.is_empty() && !self.writing => {
                self.received = 0;
                self.writing = true;
                status = wire::RESP_ACK as u8;
            }
            wire::CMD_DIRECT_WRITE_DATA if self.writing && !payload.is_empty() => {
                if let Some(end) = self
                    .received
                    .checked_add(payload.len())
                    .filter(|&n| n <= self.expected)
                {
                    data_offset = Some(self.received);
                    self.received = end;
                    status = wire::RESP_ACK as u8;
                }
            }
            wire::CMD_DIRECT_WRITE_END
                if self.writing && payload.is_empty() && self.received == self.expected =>
            {
                self.writing = false;
                status = wire::RESP_ACK as u8;
                image_complete = true;
            }
            _ => {}
        }
        Ok(DeviceReply {
            response: [status, command],
            image_complete,
            data_offset,
        })
    }
}

/// Routes multiple transport connections to one display receiver.
///
/// Each live connection must receive a distinct generation from the transport.
/// The owner is released explicitly on disconnect or after a complete upload.
pub struct SharedDevice<const CAPACITY: usize> {
    core: DeviceCore<CAPACITY>,
    owner: Option<u32>,
    next_generation: u32,
    connections: [Option<u32>; 4],
}

impl<const CAPACITY: usize> SharedDevice<CAPACITY> {
    pub fn new(display: DisplayConfiguration) -> Result<Self, DeviceError> {
        Ok(Self {
            core: DeviceCore::new(display)?,
            owner: None,
            next_generation: 0,
            connections: [None; 4],
        })
    }

    /// Register a connection and return its unique generation. Generations are
    /// never reused during this receiver's lifetime, including after disconnect.
    pub fn connect(&mut self) -> Result<u32, DeviceError> {
        let slot = self
            .connections
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(DeviceError::ConnectionCapacity)?;
        let generation = self
            .next_generation
            .checked_add(1)
            .ok_or(DeviceError::GenerationExhausted)?;
        self.next_generation = generation;
        *slot = Some(generation);
        Ok(generation)
    }

    pub fn on_request(
        &mut self,
        generation: u32,
        request: &[u8],
    ) -> Result<DeviceReply, DeviceError> {
        if !self.connections.contains(&Some(generation)) {
            return Err(DeviceError::RetiredConnection);
        }
        let (&prefix, rest) = request.split_first().ok_or(DeviceError::InvalidRequest)?;
        let (&command, _) = rest.split_first().ok_or(DeviceError::InvalidRequest)?;
        if prefix != CURRENT_COMMAND_ENVELOPE_PREFIX {
            return Err(DeviceError::InvalidRequest);
        }
        if self.owner.is_some_and(|owner| owner != generation) {
            return Ok(DeviceReply {
                response: [wire::RESP_NACK as u8, command],
                image_complete: false,
                data_offset: None,
            });
        }
        let result = self.core.on_request(request)?;
        if self.owner.is_none()
            && u32::from(command) == wire::CMD_DIRECT_WRITE_START
            && result.response[0] == wire::RESP_ACK as u8
        {
            self.owner = Some(generation);
        }
        if result.image_complete {
            self.owner = None;
        }
        Ok(result)
    }

    /// Discard an owner's incomplete upload state.
    /// Returns whether this connection owned an upload. The caller must also
    /// abort or recover any panel-side staging for that connection.
    pub fn abort_upload(&mut self, generation: u32) -> bool {
        if self.owner != Some(generation) {
            return false;
        }
        self.core.writing = false;
        self.core.received = 0;
        self.owner = None;
        true
    }

    pub fn disconnect(&mut self, generation: u32) {
        self.abort_upload(generation);
        if let Some(slot) = self
            .connections
            .iter_mut()
            .find(|slot| **slot == Some(generation))
        {
            *slot = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_streams_chunks_and_retires_connections() {
        let display = DisplayConfiguration {
            width: 640,
            height: 480,
            color_scheme: wire::ColorScheme::Mono as u8,
        };
        let mut device = SharedDevice::<38400>::new(display).unwrap();
        assert!(core::mem::size_of_val(&device) < 128);
        let a = device.connect().unwrap();
        let b = device.connect().unwrap();
        let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
        let end = [0, wire::CMD_DIRECT_WRITE_END as u8];
        assert_eq!(
            device.on_request(a, &start).unwrap().response[0],
            wire::RESP_ACK as u8
        );
        assert_eq!(
            device.on_request(b, &start).unwrap().response[0],
            wire::RESP_NACK as u8
        );
        let mut packet = [0u8; 242];
        packet[1] = wire::CMD_DIRECT_WRITE_DATA as u8;
        for index in 0..160 {
            packet[2..].fill(index as u8);
            assert_eq!(
                device.on_request(a, &packet).unwrap().data_offset,
                Some(index * 240)
            );
        }
        assert!(device.on_request(a, &end).unwrap().image_complete);
        device.disconnect(a);
        assert_eq!(
            device.on_request(a, &start),
            Err(DeviceError::RetiredConnection)
        );
    }
    #[test]
    fn conflicting_and_invalid_packets_preserve_upload_progress() {
        let display = DisplayConfiguration {
            width: 9,
            height: 3,
            color_scheme: wire::ColorScheme::Mono as u8,
        };
        let mut device = SharedDevice::<6>::new(display).unwrap();
        let a = device.connect().unwrap();
        let b = device.connect().unwrap();
        let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
        let end = [0, wire::CMD_DIRECT_WRITE_END as u8];
        let data = wire::CMD_DIRECT_WRITE_DATA as u8;
        device.on_request(a, &start).unwrap();
        assert_eq!(
            device
                .on_request(a, &[0, data, 1, 2, 3])
                .unwrap()
                .data_offset,
            Some(0)
        );
        assert_eq!(
            device.on_request(a, &start).unwrap().response[0],
            wire::RESP_NACK as u8
        );
        assert_eq!(
            device.on_request(b, &[0, data, 9]).unwrap().response[0],
            wire::RESP_NACK as u8
        );
        assert_eq!(
            device
                .on_request(a, &[0, data, 4, 5, 6, 7])
                .unwrap()
                .response[0],
            wire::RESP_NACK as u8
        );
        assert_eq!(
            device
                .on_request(a, &[0, data, 4, 5, 6])
                .unwrap()
                .data_offset,
            Some(3)
        );
        assert!(device.on_request(a, &end).unwrap().image_complete);
        assert!(device.on_request(a, &start).is_ok());
        assert!(!device.abort_upload(b));
        assert!(device.abort_upload(a));
        assert_eq!(
            device.on_request(b, &start).unwrap().response[0],
            wire::RESP_ACK as u8
        );
    }

    #[test]
    fn connection_capacity_and_exhaustion_fail_closed() {
        let display = DisplayConfiguration {
            width: 9,
            height: 3,
            color_scheme: wire::ColorScheme::Mono as u8,
        };
        let mut device = SharedDevice::<6>::new(display).unwrap();
        for generation in 1..=4 {
            assert_eq!(device.connect(), Ok(generation));
        }
        assert_eq!(device.connect(), Err(DeviceError::ConnectionCapacity));
        device.disconnect(2);
        assert_eq!(device.connect(), Ok(5));
        device.disconnect(5);
        device.next_generation = u32::MAX;
        assert_eq!(device.connect(), Err(DeviceError::GenerationExhausted));
        assert_eq!(
            device.on_request(2, &[0, wire::CMD_DIRECT_WRITE_START as u8]),
            Err(DeviceError::RetiredConnection)
        );
    }
}
